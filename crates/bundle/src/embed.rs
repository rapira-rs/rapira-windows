use std::fs::{self, File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::mem::offset_of;
use std::ops::Range;
use std::path::{Path, PathBuf};

use anyhow::{Context, ensure};
use object::LittleEndian as LE;
use object::pe;
use object::read::pe::PeFile64;

use crate::archive::{MAGIC, MAX_MANIFEST_BYTES, MAX_PAYLOAD_BYTES, paths_equal_ci};
use crate::temp;

const TRAILER_MAGIC: &[u8; 16] = b"RAPIRA_TRAILER\0\0";
const TRAILER_LEN: usize = 8 + TRAILER_MAGIC.len();
const MAX_EMBEDDED_BYTES: u64 = MAX_PAYLOAD_BYTES + MAX_MANIFEST_BYTES as u64 + 1024;
const DOS_HEADER_SIZE: usize = size_of::<pe::ImageDosHeader>();
const NT_HEADERS64_SIZE: usize = size_of::<pe::ImageNtHeaders64>();
const DATA_DIR_SIZE: usize = size_of::<pe::ImageDataDirectory>();

/// Embeds `bundle_bytes` into a copy of `base_binary` and writes the packed executable atomically to `output`.
pub fn embed_into_binary(
    base_binary: &[u8],
    bundle_bytes: &[u8],
    output: &Path,
) -> anyhow::Result<()> {
    ensure_not_current_exe(output)?;
    let out_bytes = embed_bytes(base_binary, bundle_bytes)?;

    let parent = output
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .with_context(|| format!("creating output directory {}", parent.display()))?;

    let (mut file, mut guard) =
        temp::create_unique(parent, ".rapira-pack-", ".tmp", false, |tmp_path| {
            OpenOptions::new()
                .write(true)
                .create_new(true)
                .open(tmp_path)
        })
        .map_err(|(tmp_path, e)| {
            anyhow::Error::new(e)
                .context(format!("creating temporary output {}", tmp_path.display()))
        })?;

    file.write_all(&out_bytes)
        .with_context(|| format!("writing packed binary {}", guard.path().display()))?;
    file.sync_all()
        .with_context(|| format!("syncing packed binary {}", guard.path().display()))?;
    drop(file);

    fs::rename(guard.path(), output)
        .with_context(|| format!("moving packed binary to {}", output.display()))?;
    guard.disarm();
    Ok(())
}

/// Returns `true` when `bytes` already contains an embedded Rapira bundle trailer.
pub fn binary_has_embedded_bundle(bytes: &[u8]) -> bool {
    extract_from_bytes(bytes).is_some()
}

/// Returns `true` when the currently running executable already carries an embedded bundle.
pub fn has_embedded_bundle() -> anyhow::Result<bool> {
    let mut file = open_current_exe()?;
    Ok(locate_in_file(&mut file)?.is_some())
}

/// Reads the raw embedded bundle bytes from the currently running executable, if present.
pub fn find_embedded() -> anyhow::Result<Option<Vec<u8>>> {
    let mut file = open_current_exe()?;
    let Some(range) = locate_in_file(&mut file)? else {
        return Ok(None);
    };
    let len =
        usize::try_from(range.end - range.start).context("embedded bundle length overflow")?;
    let mut buf = vec![0u8; len];
    file.seek(SeekFrom::Start(range.start))
        .context("seeking to embedded bundle")?;
    file.read_exact(&mut buf)
        .context("reading embedded bundle from executable")?;
    Ok(Some(buf))
}

fn ensure_not_current_exe(output: &Path) -> anyhow::Result<()> {
    let Ok(exe) = std::env::current_exe() else {
        return Ok(());
    };
    let exe_canon = strip_verbatim(&fs::canonicalize(&exe).unwrap_or(exe));
    let out_canon = strip_verbatim(&resolve_output_path(output)?);
    ensure!(
        !paths_equal_ci(&exe_canon, &out_canon),
        "refusing to overwrite the currently running executable {}",
        output.display()
    );
    Ok(())
}

fn resolve_output_path(output: &Path) -> anyhow::Result<PathBuf> {
    if let Ok(canon) = fs::canonicalize(output) {
        return Ok(canon);
    }
    let abs = std::path::absolute(output)
        .with_context(|| format!("resolving output path {}", output.display()))?;
    let Some(file_name) = abs.file_name() else {
        return Ok(abs);
    };
    let parent = abs
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let canon_parent = fs::canonicalize(parent).unwrap_or_else(|_| parent.to_path_buf());
    Ok(canon_parent.join(file_name))
}

/// Removes Windows verbatim prefixes (`\\?\` and `\\?\UNC\`) so host paths resolve normally.
pub fn strip_verbatim(path: &Path) -> PathBuf {
    let s = path.to_string_lossy();
    if let Some(unc) = s.strip_prefix(r"\\?\UNC\") {
        PathBuf::from(format!(r"\\{unc}"))
    } else if let Some(rest) = s.strip_prefix(r"\\?\") {
        PathBuf::from(rest)
    } else {
        path.to_path_buf()
    }
}

fn parse_supported_pe64(bytes: &[u8]) -> anyhow::Result<PeFile64<'_>> {
    let pe = PeFile64::parse(bytes).context("base binary is not a valid 64-bit PE executable")?;
    let machine = pe.nt_headers().file_header.machine.get(LE);
    ensure!(
        matches!(
            machine,
            pe::IMAGE_FILE_MACHINE_AMD64 | pe::IMAGE_FILE_MACHINE_ARM64
        ),
        "unsupported PE machine {:#x} (expected AMD64 or ARM64)",
        machine.0
    );
    Ok(pe)
}

fn embed_bytes(base_binary: &[u8], bundle_bytes: &[u8]) -> anyhow::Result<Vec<u8>> {
    ensure!(
        bundle_bytes.starts_with(MAGIC),
        "bundle payload does not start with valid bundle magic"
    );
    ensure!(
        (bundle_bytes.len() as u64) <= MAX_EMBEDDED_BYTES,
        "bundle payload exceeds maximum embedded size"
    );
    let pe = parse_supported_pe64(base_binary)?;
    ensure!(
        extract_from_bytes(base_binary).is_none(),
        "base binary already contains an embedded bundle"
    );

    let nt_off = usize::try_from(pe.dos_header().nt_headers_offset())
        .context("PE NT headers offset overflow")?;
    let checksum_off = nt_off
        + offset_of!(pe::ImageNtHeaders64, optional_header)
        + offset_of!(pe::ImageOptionalHeader64, check_sum);

    let mut copy_len = base_binary.len();
    let mut clear_cert_dir_off = None;

    if let Some(cert_dir) = pe
        .data_directories()
        .iter()
        .nth(pe::IMAGE_DIRECTORY_ENTRY_SECURITY)
    {
        let cert_off = cert_dir.virtual_address.get(LE) as usize;
        let cert_size = cert_dir.size.get(LE) as usize;
        if cert_off != 0 || cert_size != 0 {
            let dir_off =
                nt_off + NT_HEADERS64_SIZE + pe::IMAGE_DIRECTORY_ENTRY_SECURITY * DATA_DIR_SIZE;
            ensure!(
                dir_off + DATA_DIR_SIZE <= base_binary.len(),
                "PE certificate directory entry exceeds binary size"
            );
            clear_cert_dir_off = Some(dir_off);
            if cert_off > 0 && cert_size > 0 {
                let cert_end = cert_off
                    .checked_add(cert_size)
                    .ok_or_else(|| anyhow::anyhow!("PE certificate table offset overflow"))?;
                ensure!(
                    cert_end <= base_binary.len(),
                    "PE certificate table exceeds binary size"
                );
                let min_overlay = pe_min_overlay_offset(&pe, nt_off)?;
                ensure!(
                    cert_off >= min_overlay,
                    "PE certificate table overlaps PE headers or sections"
                );
                ensure!(
                    base_binary.len() - cert_end < 8,
                    "PE certificate table does not end at EOF"
                );
                copy_len = cert_off;
            }
        }
    }

    let mut out = Vec::with_capacity(copy_len + bundle_bytes.len() + TRAILER_LEN);
    out.extend_from_slice(&base_binary[..copy_len]);
    if let Some(dir_off) = clear_cert_dir_off {
        out[dir_off..dir_off + DATA_DIR_SIZE].fill(0);
    }
    out[checksum_off..checksum_off + 4].fill(0);
    out.extend_from_slice(bundle_bytes);
    out.extend_from_slice(&(bundle_bytes.len() as u64).to_le_bytes());
    out.extend_from_slice(TRAILER_MAGIC);
    Ok(out)
}

fn pe_min_overlay_offset(pe: &PeFile64<'_>, nt_off: usize) -> anyhow::Result<usize> {
    let fh = &pe.nt_headers().file_header;
    let opt = &pe.nt_headers().optional_header;
    let opt_size = usize::from(fh.size_of_optional_header.get(LE));
    let sections_count = usize::from(fh.number_of_sections.get(LE));
    let mut min_end = nt_off
        .checked_add(4 + pe::IMAGE_SIZEOF_FILE_HEADER + opt_size)
        .and_then(|v| v.checked_add(sections_count * size_of::<pe::ImageSectionHeader>()))
        .ok_or_else(|| anyhow::anyhow!("PE headers size overflow"))?;
    min_end = min_end.max(usize::try_from(opt.size_of_headers.get(LE)).unwrap_or(usize::MAX));
    for section in pe.section_table().iter() {
        let raw_ptr = usize::try_from(section.pointer_to_raw_data.get(LE)).unwrap_or(usize::MAX);
        let raw_size = usize::try_from(section.size_of_raw_data.get(LE)).unwrap_or(usize::MAX);
        if raw_ptr > 0 && raw_size > 0 {
            let sec_end = raw_ptr
                .checked_add(raw_size)
                .ok_or_else(|| anyhow::anyhow!("PE section raw range overflow"))?;
            min_end = min_end.max(sec_end);
        }
    }
    Ok(min_end)
}

fn extract_from_bytes(bytes: &[u8]) -> Option<&[u8]> {
    let mut cursor = std::io::Cursor::new(bytes);
    let range = locate_bundle(&mut cursor, bytes.len() as u64).ok()??;
    let start = usize::try_from(range.start).ok()?;
    let end = usize::try_from(range.end).ok()?;
    bytes.get(start..end)
}

fn valid_cert_table_offset(cert_off: u64, cert_size: u64, file_len: u64) -> Option<u64> {
    if cert_off == 0 || cert_size == 0 {
        return None;
    }
    let cert_end = cert_off.checked_add(cert_size)?;
    if cert_end > file_len || file_len - cert_end >= 8 {
        return None;
    }
    Some(cert_off)
}

fn open_current_exe() -> anyhow::Result<File> {
    let exe = std::env::current_exe().context("locating current executable")?;
    File::open(&exe).with_context(|| format!("opening current executable {}", exe.display()))
}

fn verify_trailer_in_reader<R: Read + Seek>(
    reader: &mut R,
    trailer: &[u8],
    end: u64,
) -> anyhow::Result<Option<Range<u64>>> {
    if trailer.len() != TRAILER_LEN || &trailer[8..] != TRAILER_MAGIC {
        return Ok(None);
    }
    let len = u64::from_le_bytes(trailer[..8].try_into().expect("8-byte trailer length"));
    if len < MAGIC.len() as u64 || len > MAX_EMBEDDED_BYTES {
        return Ok(None);
    }
    let Some(start) = end
        .checked_sub(TRAILER_LEN as u64)
        .and_then(|v| v.checked_sub(len))
    else {
        return Ok(None);
    };
    reader
        .seek(SeekFrom::Start(start))
        .context("seeking to embedded bundle magic")?;
    let mut magic = [0u8; 16];
    reader
        .read_exact(&mut magic)
        .context("reading embedded bundle magic")?;
    if &magic != MAGIC {
        return Ok(None);
    }
    Ok(Some(start..start + len))
}

fn locate_in_reader<R: Read + Seek>(
    reader: &mut R,
    end: u64,
    file_len: u64,
) -> anyhow::Result<Option<Range<u64>>> {
    if end < TRAILER_LEN as u64 || end > file_len {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(end - TRAILER_LEN as u64))
        .context("seeking to embedded bundle trailer")?;
    let mut trailer = [0u8; TRAILER_LEN];
    reader
        .read_exact(&mut trailer)
        .context("reading embedded bundle trailer")?;
    verify_trailer_in_reader(reader, &trailer, end)
}

fn pe_cert_offset_from_reader<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> anyhow::Result<Option<u64>> {
    if file_len < DOS_HEADER_SIZE as u64 {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(0))
        .context("seeking to PE DOS header")?;
    let mut dos = [0u8; DOS_HEADER_SIZE];
    reader
        .read_exact(&mut dos)
        .context("reading PE DOS header")?;
    if read_u16_le(&dos, 0)? != pe::IMAGE_DOS_SIGNATURE {
        return Ok(None);
    }
    let nt_off = u64::from(read_u32_le(&dos, offset_of!(pe::ImageDosHeader, e_lfanew))?);
    let Some(nt_end) = nt_off.checked_add(NT_HEADERS64_SIZE as u64) else {
        return Ok(None);
    };
    if nt_end > file_len {
        return Ok(None);
    }

    reader
        .seek(SeekFrom::Start(nt_off))
        .context("seeking to PE NT headers")?;
    let mut nt = [0u8; NT_HEADERS64_SIZE];
    reader
        .read_exact(&mut nt)
        .context("reading PE NT headers")?;
    if read_u32_le(&nt, offset_of!(pe::ImageNtHeaders64, signature))? != pe::IMAGE_NT_SIGNATURE {
        return Ok(None);
    }
    let fh_off = offset_of!(pe::ImageNtHeaders64, file_header);
    let machine = read_u16_le(&nt, fh_off + offset_of!(pe::ImageFileHeader, machine))?;
    if machine != pe::IMAGE_FILE_MACHINE_AMD64.0 && machine != pe::IMAGE_FILE_MACHINE_ARM64.0 {
        return Ok(None);
    }
    let opt_size = u64::from(read_u16_le(
        &nt,
        fh_off + offset_of!(pe::ImageFileHeader, size_of_optional_header),
    )?);
    let opt_off = offset_of!(pe::ImageNtHeaders64, optional_header);
    if read_u16_le(&nt, opt_off + offset_of!(pe::ImageOptionalHeader64, magic))?
        != pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC
    {
        return Ok(None);
    }
    let num_dirs = read_u32_le(
        &nt,
        opt_off + offset_of!(pe::ImageOptionalHeader64, number_of_rva_and_sizes),
    )? as usize;
    let needed_opt = u64::try_from(
        size_of::<pe::ImageOptionalHeader64>()
            + (pe::IMAGE_DIRECTORY_ENTRY_SECURITY + 1) * DATA_DIR_SIZE,
    )
    .unwrap_or(u64::MAX);
    if num_dirs <= pe::IMAGE_DIRECTORY_ENTRY_SECURITY || opt_size < needed_opt {
        return Ok(None);
    }

    let cert_dir_off = nt_off
        + NT_HEADERS64_SIZE as u64
        + (pe::IMAGE_DIRECTORY_ENTRY_SECURITY * DATA_DIR_SIZE) as u64;
    if cert_dir_off + DATA_DIR_SIZE as u64 > file_len {
        return Ok(None);
    }
    reader
        .seek(SeekFrom::Start(cert_dir_off))
        .context("seeking to PE certificate table directory")?;
    let mut cert_dir = [0u8; DATA_DIR_SIZE];
    reader
        .read_exact(&mut cert_dir)
        .context("reading PE certificate table directory")?;
    let cert_off = u64::from(read_u32_le(&cert_dir, 0)?);
    let cert_size = u64::from(read_u32_le(&cert_dir, 4)?);
    Ok(valid_cert_table_offset(cert_off, cert_size, file_len))
}

fn locate_before_cert_in_reader<R: Read + Seek>(
    reader: &mut R,
    cert_off: u64,
    file_len: u64,
) -> anyhow::Result<Option<Range<u64>>> {
    if cert_off < TRAILER_LEN as u64 || cert_off > file_len {
        return Ok(None);
    }
    let max_pad = if cert_off.is_multiple_of(8) {
        7.min(cert_off - TRAILER_LEN as u64) as usize
    } else {
        0
    };
    let read_len = TRAILER_LEN + max_pad;
    let window_start = cert_off - read_len as u64;
    reader
        .seek(SeekFrom::Start(window_start))
        .context("seeking before PE certificate table")?;
    let mut window = [0u8; TRAILER_LEN + 7];
    let buf = &mut window[..read_len];
    reader
        .read_exact(buf)
        .context("reading embedded bundle trailer before PE certificate table")?;

    for pad in 0..=max_pad {
        let end_in_buf = read_len - pad;
        if !buf[end_in_buf..read_len].iter().all(|&b| b == 0) {
            break;
        }
        let trailer = &buf[end_in_buf - TRAILER_LEN..end_in_buf];
        let end = cert_off - pad as u64;
        if let Some(range) = verify_trailer_in_reader(reader, trailer, end)? {
            return Ok(Some(range));
        }
    }
    Ok(None)
}

fn locate_bundle<R: Read + Seek>(
    reader: &mut R,
    file_len: u64,
) -> anyhow::Result<Option<Range<u64>>> {
    if let Some(range) = locate_in_reader(reader, file_len, file_len)? {
        return Ok(Some(range));
    }
    let Some(cert_off) = pe_cert_offset_from_reader(reader, file_len)? else {
        return Ok(None);
    };
    locate_before_cert_in_reader(reader, cert_off, file_len)
}

fn locate_in_file(file: &mut File) -> anyhow::Result<Option<Range<u64>>> {
    let file_len = file
        .metadata()
        .context("reading current executable metadata")?
        .len();
    locate_bundle(file, file_len)
}

fn read_u16_le(buf: &[u8], off: usize) -> anyhow::Result<u16> {
    let slice: [u8; 2] = buf
        .get(off..off + 2)
        .ok_or_else(|| anyhow::anyhow!("unexpected EOF reading u16"))?
        .try_into()?;
    Ok(u16::from_le_bytes(slice))
}

fn read_u32_le(buf: &[u8], off: usize) -> anyhow::Result<u32> {
    let slice: [u8; 4] = buf
        .get(off..off + 4)
        .ok_or_else(|| anyhow::anyhow!("unexpected EOF reading u32"))?
        .try_into()?;
    Ok(u32::from_le_bytes(slice))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_u16_le(buf: &mut [u8], off: usize, val: u16) {
        buf[off..off + 2].copy_from_slice(&val.to_le_bytes());
    }

    fn write_u32_le(buf: &mut [u8], off: usize, val: u32) {
        buf[off..off + 4].copy_from_slice(&val.to_le_bytes());
    }

    fn fake_bundle(body: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(MAGIC.len() + body.len());
        out.extend_from_slice(MAGIC);
        out.extend_from_slice(body);
        out
    }

    fn minimal_pe64(machine: pe::Machine, with_cert_table: bool) -> Vec<u8> {
        // Layout:
        // [0x000..0x040] DOS header (e_lfanew = 0x80)
        // [0x080..0x188] NT headers + 16 data directories (264 bytes)
        // [0x188..0x1b0] .text section header (40 bytes)
        // [0x200..0x400] .text raw data (512 bytes)
        // [0x400..0x440] optional WIN_CERTIFICATE (64 bytes)
        let nt_off = 0x80usize;
        let cert_off = 0x400usize;
        let cert_size = if with_cert_table { 64usize } else { 0usize };
        let total = cert_off + cert_size;
        let mut buf = vec![0u8; total];

        write_u16_le(&mut buf, 0, pe::IMAGE_DOS_SIGNATURE);
        write_u32_le(
            &mut buf,
            offset_of!(pe::ImageDosHeader, e_lfanew),
            nt_off as u32,
        );

        write_u32_le(&mut buf, nt_off, pe::IMAGE_NT_SIGNATURE);
        let fh_off = nt_off + offset_of!(pe::ImageNtHeaders64, file_header);
        write_u16_le(
            &mut buf,
            fh_off + offset_of!(pe::ImageFileHeader, machine),
            machine.0,
        );
        write_u16_le(
            &mut buf,
            fh_off + offset_of!(pe::ImageFileHeader, number_of_sections),
            1,
        );
        let opt_total_size = size_of::<pe::ImageOptionalHeader64>()
            + pe::IMAGE_NUMBEROF_DIRECTORY_ENTRIES * DATA_DIR_SIZE;
        write_u16_le(
            &mut buf,
            fh_off + offset_of!(pe::ImageFileHeader, size_of_optional_header),
            opt_total_size as u16,
        );
        write_u16_le(
            &mut buf,
            fh_off + offset_of!(pe::ImageFileHeader, characteristics),
            (pe::IMAGE_FILE_EXECUTABLE_IMAGE | pe::IMAGE_FILE_LARGE_ADDRESS_AWARE).0,
        );

        let opt_off = nt_off + offset_of!(pe::ImageNtHeaders64, optional_header);
        write_u16_le(
            &mut buf,
            opt_off + offset_of!(pe::ImageOptionalHeader64, magic),
            pe::IMAGE_NT_OPTIONAL_HDR64_MAGIC,
        );
        write_u32_le(
            &mut buf,
            opt_off + offset_of!(pe::ImageOptionalHeader64, section_alignment),
            0x1000,
        );
        write_u32_le(
            &mut buf,
            opt_off + offset_of!(pe::ImageOptionalHeader64, file_alignment),
            0x200,
        );
        write_u32_le(
            &mut buf,
            opt_off + offset_of!(pe::ImageOptionalHeader64, size_of_image),
            0x2000,
        );
        write_u32_le(
            &mut buf,
            opt_off + offset_of!(pe::ImageOptionalHeader64, size_of_headers),
            0x200,
        );
        if with_cert_table {
            write_u32_le(
                &mut buf,
                opt_off + offset_of!(pe::ImageOptionalHeader64, check_sum),
                0xdead_beef,
            );
        }
        write_u32_le(
            &mut buf,
            opt_off + offset_of!(pe::ImageOptionalHeader64, number_of_rva_and_sizes),
            pe::IMAGE_NUMBEROF_DIRECTORY_ENTRIES as u32,
        );

        if with_cert_table {
            let cert_dir_off =
                nt_off + NT_HEADERS64_SIZE + pe::IMAGE_DIRECTORY_ENTRY_SECURITY * DATA_DIR_SIZE;
            write_u32_le(&mut buf, cert_dir_off, cert_off as u32);
            write_u32_le(&mut buf, cert_dir_off + 4, cert_size as u32);
            buf[cert_off..cert_off + cert_size].fill(0xaa);
        }

        let sec_off =
            nt_off + NT_HEADERS64_SIZE + pe::IMAGE_NUMBEROF_DIRECTORY_ENTRIES * DATA_DIR_SIZE;
        buf[sec_off..sec_off + 5].copy_from_slice(b".text");
        write_u32_le(
            &mut buf,
            sec_off + offset_of!(pe::ImageSectionHeader, virtual_size),
            0x100,
        );
        write_u32_le(
            &mut buf,
            sec_off + offset_of!(pe::ImageSectionHeader, virtual_address),
            0x1000,
        );
        write_u32_le(
            &mut buf,
            sec_off + offset_of!(pe::ImageSectionHeader, size_of_raw_data),
            0x200,
        );
        write_u32_le(
            &mut buf,
            sec_off + offset_of!(pe::ImageSectionHeader, pointer_to_raw_data),
            0x200,
        );

        buf
    }

    fn sign_packed_pe64(packed: &[u8]) -> Vec<u8> {
        let mut out = packed.to_vec();
        let pad = (8 - (out.len() % 8)) % 8;
        out.resize(out.len() + pad, 0);
        let cert_off = out.len();
        let cert_size = 96usize;
        out.resize(cert_off + cert_size, 0x55);

        let nt_off = read_u32_le(&out, offset_of!(pe::ImageDosHeader, e_lfanew)).unwrap() as usize;
        let checksum_off = nt_off
            + offset_of!(pe::ImageNtHeaders64, optional_header)
            + offset_of!(pe::ImageOptionalHeader64, check_sum);
        write_u32_le(&mut out, checksum_off, 0x1234_5678);

        let cert_dir_off =
            nt_off + NT_HEADERS64_SIZE + pe::IMAGE_DIRECTORY_ENTRY_SECURITY * DATA_DIR_SIZE;
        write_u32_le(&mut out, cert_dir_off, cert_off as u32);
        write_u32_le(&mut out, cert_dir_off + 4, cert_size as u32);
        out
    }

    #[test]
    fn strip_verbatim_removes_windows_device_prefixes() {
        struct Case {
            name: &'static str,
            input: &'static str,
            want: &'static str,
        }
        let cases = [
            Case {
                name: "strips drive verbatim prefix",
                input: r"\\?\C:\app\index.php",
                want: r"C:\app\index.php",
            },
            Case {
                name: "rewrites unc verbatim prefix",
                input: r"\\?\UNC\fileserver\share\index.php",
                want: r"\\fileserver\share\index.php",
            },
            Case {
                name: "leaves standard drive path unchanged",
                input: r"C:\app\index.php",
                want: r"C:\app\index.php",
            },
            Case {
                name: "leaves vfs path unchanged",
                input: "/app/index.php",
                want: "/app/index.php",
            },
        ];
        for case in cases {
            assert_eq!(
                strip_verbatim(Path::new(case.input)),
                PathBuf::from(case.want),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn embed_and_extract_pe64_round_trip_cases() {
        let mut unsigned_with_checksum = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, false);
        let checksum_off = 0x80usize
            + offset_of!(pe::ImageNtHeaders64, optional_header)
            + offset_of!(pe::ImageOptionalHeader64, check_sum);
        write_u32_le(&mut unsigned_with_checksum, checksum_off, 0x1234_5678);

        struct Case {
            name: &'static str,
            base: Vec<u8>,
            payload_len: usize,
            expected_base_len: usize,
        }
        let cases = [
            Case {
                name: "unsigned amd64 pe64 embeds and extracts trailer cleanly",
                base: minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, false),
                payload_len: 37,
                expected_base_len: 0x400,
            },
            Case {
                name: "unsigned amd64 pe64 with checksum clears checksum before embedding",
                base: unsigned_with_checksum,
                payload_len: 24,
                expected_base_len: 0x400,
            },
            Case {
                name: "unsigned arm64 pe64 embeds and extracts trailer cleanly",
                base: minimal_pe64(pe::IMAGE_FILE_MACHINE_ARM64, false),
                payload_len: 40,
                expected_base_len: 0x400,
            },
            Case {
                name: "signed amd64 pe64 strips certificate table and checksum before embedding",
                base: minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, true),
                payload_len: 19,
                expected_base_len: 0x400,
            },
        ];

        for case in cases {
            let bundle = fake_bundle(&vec![0x5a; case.payload_len]);
            assert!(!binary_has_embedded_bundle(&case.base), "{}", case.name);
            let packed = embed_bytes(&case.base, &bundle).expect(case.name);
            assert_eq!(
                packed.len(),
                case.expected_base_len + bundle.len() + TRAILER_LEN,
                "{}",
                case.name
            );
            let pe = PeFile64::parse(packed.as_slice()).expect(case.name);
            assert!(
                pe.data_directory(pe::IMAGE_DIRECTORY_ENTRY_SECURITY)
                    .is_none(),
                "{}: certificate directory must be cleared",
                case.name
            );
            assert_eq!(
                pe.nt_headers().optional_header.check_sum.get(LE),
                0,
                "{}: checksum must be cleared",
                case.name
            );
            assert!(binary_has_embedded_bundle(&packed), "{}", case.name);
            assert_eq!(
                extract_from_bytes(&packed),
                Some(bundle.as_slice()),
                "{}",
                case.name
            );

            let mut cursor = std::io::Cursor::new(packed.as_slice());
            let range = locate_in_reader(&mut cursor, packed.len() as u64, packed.len() as u64)
                .expect(case.name)
                .expect(case.name);
            assert_eq!(
                &packed[range.start as usize..range.end as usize],
                bundle.as_slice(),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn post_pack_signed_pe64_preserves_embedded_bundle_cases() {
        struct Case {
            name: &'static str,
            payload_len: usize,
        }
        let cases = [
            Case {
                name: "8-byte aligned bundle before Authenticode certificate",
                payload_len: 32,
            },
            Case {
                name: "unaligned bundle padded by signtool before Authenticode certificate",
                payload_len: 37,
            },
            Case {
                name: "1-byte remainder before Authenticode certificate",
                payload_len: 33,
            },
        ];
        for case in cases {
            let base = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, false);
            let bundle = fake_bundle(&vec![0x33; case.payload_len]);
            let packed = embed_bytes(&base, &bundle).expect(case.name);
            let signed = sign_packed_pe64(&packed);

            assert!(binary_has_embedded_bundle(&signed), "{}", case.name);
            assert_eq!(
                extract_from_bytes(&signed),
                Some(bundle.as_slice()),
                "{}",
                case.name
            );

            let mut cursor = std::io::Cursor::new(signed.as_slice());
            let file_len = signed.len() as u64;
            assert!(
                locate_in_reader(&mut cursor, file_len, file_len)
                    .expect(case.name)
                    .is_none(),
                "{}: EOF should contain certificate, not trailer",
                case.name
            );
            let cert_off = pe_cert_offset_from_reader(&mut cursor, file_len)
                .expect(case.name)
                .expect(case.name);
            let range = locate_before_cert_in_reader(&mut cursor, cert_off, file_len)
                .expect(case.name)
                .expect(case.name);
            assert_eq!(
                &signed[range.start as usize..range.end as usize],
                bundle.as_slice(),
                "{}",
                case.name
            );
        }
    }

    #[test]
    fn embed_bytes_rejects_invalid_inputs() {
        let valid_pe = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, false);
        let bundle = fake_bundle(b"payload");
        let already_packed = embed_bytes(&valid_pe, &bundle).unwrap();
        let unsupported_machine = minimal_pe64(pe::IMAGE_FILE_MACHINE_I386, false);

        let mut bad_cert_oob = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, true);
        let nt_off = 0x80usize;
        let cert_dir_off =
            nt_off + NT_HEADERS64_SIZE + pe::IMAGE_DIRECTORY_ENTRY_SECURITY * DATA_DIR_SIZE;
        write_u32_le(&mut bad_cert_oob, cert_dir_off + 4, 4096);

        let mut bad_cert_overlap = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, true);
        write_u32_le(&mut bad_cert_overlap, cert_dir_off, 0x280);

        struct Case {
            name: &'static str,
            base: Vec<u8>,
            want_err: &'static str,
        }
        let cases = [
            Case {
                name: "empty binary rejected",
                base: Vec::new(),
                want_err: "not a valid 64-bit PE",
            },
            Case {
                name: "non-PE binary rejected",
                base: b"\x7fELFnotpe".to_vec(),
                want_err: "not a valid 64-bit PE",
            },
            Case {
                name: "unsupported machine rejected",
                base: unsupported_machine,
                want_err: "unsupported PE machine",
            },
            Case {
                name: "already packed PE rejected",
                base: already_packed,
                want_err: "already contains an embedded bundle",
            },
            Case {
                name: "out-of-bounds certificate table rejected",
                base: bad_cert_oob,
                want_err: "certificate table exceeds binary size",
            },
            Case {
                name: "certificate table overlapping PE sections rejected",
                base: bad_cert_overlap,
                want_err: "overlaps PE headers or sections",
            },
        ];

        for case in cases {
            let err = embed_bytes(&case.base, &bundle).expect_err(case.name);
            assert!(
                err.to_string().contains(case.want_err),
                "{}: expected {:?}, got {err}",
                case.name,
                case.want_err
            );
        }
    }

    #[test]
    fn binary_has_embedded_bundle_rejects_malformed_inputs() {
        let mut pe_wrong_magic = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, false);
        pe_wrong_magic.extend_from_slice(b"NOT_A_BUNDLE_000");
        pe_wrong_magic.extend_from_slice(&16u64.to_le_bytes());
        pe_wrong_magic.extend_from_slice(TRAILER_MAGIC);

        let mut pe_huge_len = minimal_pe64(pe::IMAGE_FILE_MACHINE_AMD64, false);
        pe_huge_len.extend_from_slice(&u64::MAX.to_le_bytes());
        pe_huge_len.extend_from_slice(TRAILER_MAGIC);

        struct Case {
            name: &'static str,
            bytes: Vec<u8>,
        }
        let cases = [
            Case {
                name: "empty buffer",
                bytes: Vec::new(),
            },
            Case {
                name: "non-executable bytes",
                bytes: b"not an executable".to_vec(),
            },
            Case {
                name: "PE64 trailer with wrong bundle magic",
                bytes: pe_wrong_magic,
            },
            Case {
                name: "PE64 trailer with overflowing bundle length",
                bytes: pe_huge_len,
            },
        ];
        for case in cases {
            assert!(!binary_has_embedded_bundle(&case.bytes), "{}", case.name);
        }
    }
}
