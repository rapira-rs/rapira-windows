#include "rapira_sapi.h"

#include <fcntl.h>
#include <io.h>

// PHP can abort the request on a broken pipe. Keep that bailout inside C.
static size_t cli_write(const char *data, size_t length) {
    size_t written = fwrite(data, 1, length, stdout);
    if (written != length) {
        EG(exit_status) = 255;
        php_handle_aborted_connection();
    }
    return written;
}

static void cli_flush(void *context) {
    (void)context;
    if (fflush(stdout) != 0 && errno != EBADF) {
        EG(exit_status) = 255;
        php_handle_aborted_connection();
    }
}

static void cli_log(const char *message, int type) {
    (void)type;
    fprintf(stderr, "%s\n", message);
}

void rapira_cli_setup(sapi_module_struct *module) {
    _setmode(_fileno(stdin), _O_BINARY);
    _setmode(_fileno(stdout), _O_BINARY);
    _setmode(_fileno(stderr), _O_BINARY);
    setvbuf(stdout, NULL, _IONBF, 0);
    module->ub_write = cli_write;
    module->flush = cli_flush;
    module->log_message = cli_log;
}

// Keep the underlying handles open for extensions that write during shutdown.
// https://github.com/php/php-src/blob/php-8.6.0/sapi/cli/php_cli.c#L512-L554
static void cli_stream(const char *name, size_t len, const char *uri,
                       const char *mode) {
    php_stream *stream = php_stream_open_wrapper(uri, mode, 0, NULL);
    if (!stream) {
        return;
    }
    stream->flags |= PHP_STREAM_FLAG_NO_RSCR_DTOR_CLOSE;
    zend_constant c = {0};
    php_stream_to_zval(stream, &c.value);
    Z_CONSTANT_FLAGS(c.value) = 0;
    c.name = zend_string_init_interned(name, len, 0);
    zend_register_constant(&c);
}

bool rapira_cli_execute(const char *path) {
    FILE *fp = VCWD_FOPEN(path, "rb");
    if (!fp) {
        fprintf(stderr, "Could not open input file: %s\n", path);
        return false;
    }
    CG(skip_shebang) = 1;
    PG(during_request_startup) = 0;
    zend_file_handle fh = {0};
    zend_stream_init_fp(&fh, fp, path);
    fh.primary_script = true;
    zend_try {
        cli_stream(ZEND_STRL("STDIN"), "php://stdin", "rb");
        cli_stream(ZEND_STRL("STDOUT"), "php://stdout", "wb");
        cli_stream(ZEND_STRL("STDERR"), "php://stderr", "wb");
        (void)php_execute_script(&fh);
    }
    zend_end_try();
    zend_destroy_file_handle(&fh);
    return true;
}
