#ifndef RAPIRA_SAPI_H
#define RAPIRA_SAPI_H

// Bindgen needs a pointer-sized representation of the Windows vectorcall handlers.
// https://learn.microsoft.com/en-us/cpp/cpp/vectorcall?view=msvc-170
#ifdef RAPIRA_BINDGEN
#define PHP_HAVE_BUILTIN_SADDL_OVERFLOW 1
#define PHP_HAVE_BUILTIN_SADDLL_OVERFLOW 1
#define PHP_HAVE_BUILTIN_SSUBL_OVERFLOW 1
#define PHP_HAVE_BUILTIN_SSUBLL_OVERFLOW 1
#define PHP_HAVE_BUILTIN_SMULL_OVERFLOW 1
#define PHP_HAVE_BUILTIN_SMULLL_OVERFLOW 1
#include <Zend/zend_portability.h>
#undef ZEND_FASTCALL
#define ZEND_FASTCALL
#endif

// clang-format off
#include <TSRM/TSRM.h>
#include <Zend/zend.h>
#include <Zend/zend_API.h>
#include <Zend/zend_compile.h>
#include <Zend/zend_globals.h>
#include <Zend/zend_exceptions.h>
#include <Zend/zend_enum.h>
#include <Zend/zend_fibers.h>
#include <Zend/zend_interfaces.h>
#include <main/php.h>
#include <ext/standard/basic_functions.h>
#include <main/SAPI.h>
#include <main/php_main.h>
#include <main/php_output.h>
#include <main/php_variables.h>
// clang-format on

#ifndef ZTS
#error "rapira-windows requires ZTS PHP headers."
#endif

#ifdef HAVE_PHP_SESSION
#include <ext/session/php_session.h>
#endif
#include <Zend/zend_observer.h>
#include <ext/json/php_json.h>
#include <ext/spl/spl_exceptions.h>
#include <ext/standard/head.h>
#include <main/php_ini.h>
#include <main/php_memory_streams.h>
#include <main/php_streams.h>

ZEND_TSRMLS_CACHE_EXTERN()

void rapira_sapi_startup(sapi_module_struct *sf);
void rapira_tsrmls_cache_update(void);
unsigned int rapira_headers_php_version_id(void);
const char *rapira_getcwd(void);
int rapira_chdir(const char *directory);
void rapira_init_call_stack(void);

#if PHP_VERSION_ID >= 80500
void rapira_zend_hash_internal_pointer_reset_ex(const HashTable *ht,
                                                HashPosition *pos);
zval *rapira_zend_hash_get_current_data_ex(const HashTable *ht,
                                           const HashPosition *pos);
zend_hash_key_type rapira_zend_hash_get_current_key_ex(const HashTable *ht,
                                                       zend_string **str_index,
                                                       zend_ulong *num_index,
                                                       const HashPosition *pos);
zend_result rapira_zend_hash_move_forward_ex(const HashTable *ht,
                                             HashPosition *pos);
#else
void rapira_zend_hash_internal_pointer_reset_ex(HashTable *ht,
                                                HashPosition *pos);
zval *rapira_zend_hash_get_current_data_ex(HashTable *ht,
                                           const HashPosition *pos);
int rapira_zend_hash_get_current_key_ex(const HashTable *ht,
                                        zend_string **str_index,
                                        zend_ulong *num_index,
                                        const HashPosition *pos);
zend_result rapira_zend_hash_move_forward_ex(HashTable *ht, HashPosition *pos);
#endif
zval *rapira_zend_hash_index_update(HashTable *ht, zend_ulong index,
                                    zval *value);
zval *rapira_zend_hash_str_update(HashTable *ht, const char *key, size_t len,
                                  zval *value);
zval *rapira_zend_hash_update(HashTable *ht, zend_string *key, zval *value);
zval *rapira_zend_hash_str_find(const HashTable *ht, const char *key,
                                size_t len);
zend_result rapira_zend_hash_str_del(HashTable *ht, const char *key,
                                     size_t len);
zend_result rapira_zend_hash_index_del(HashTable *ht, zend_ulong h);
void rapira_zend_hash_extend(HashTable *ht, uint32_t size, bool packed);
bool rapira_instanceof_function_slow(const zend_class_entry *instance_ce,
                                     const zend_class_entry *ce);
typedef zend_string *(*rapira_string_init_interned_fn)(const char *str,
                                                       size_t size,
                                                       bool permanent);
extern rapira_string_init_interned_fn rapira_zend_string_init_interned;

// injected by rapira_php_build::compile
#ifndef RAPIRA_VERSION
#define RAPIRA_VERSION "0.0.0-dev"
#endif

// array_init_size and zend_array_is_list need C wrappers for Rust.
void rapira_array_init(zval *zv, uint32_t size);
bool rapira_array_is_list(HashTable *ht);
// ZVAL_OBJ_COPY is a macro; the shim finds the enum case by name in ce and copies it into dst.
void rapira_zval_enum_case(zval *dst, zend_class_entry *ce, const char *name);
// ZVAL_STRINGL is a macro; the shim writes a new non-interned string into zv.
void rapira_zval_stringl(zval *zv, const char *s, size_t len);
// ZVAL_NEW_STR and ZVAL_EMPTY_STRING are macros; the shim writes a new string
// of len bytes into zv and returns its buffer for the caller to fill. For len 0
// it writes the empty string and returns NULL.
char *rapira_zval_string_alloc(zval *zv, size_t len);
// ZVAL_STRINGL_FAST is a macro; the shim registers the variable called name
// with the string value val through php_register_known_variable.
void rapira_register_known_stringl(const char *name, size_t name_len,
                                   const char *val, size_t val_len,
                                   zval *track_vars_array);
// ZVAL_STRINGL_FAST is a macro; the shim stores val in ht under key through zend_hash_update.
void rapira_hash_update_stringl(HashTable *ht, zend_string *key,
                                const char *val, size_t val_len);
// Returns a permanent interned string, which PHP never refcounts or frees.
zend_string *rapira_permanent_string(const char *s, size_t len);

// Per-thread PHP globals accessors for Rust.
sapi_globals_struct *rapira_sg(void);
zend_executor_globals *rapira_eg(void);
php_core_globals *rapira_pg(void);
zend_compiler_globals *rapira_cg(void);

// Refreshes the execution timer budget on multi-unit progress without overwriting set_time_limit().
void rapira_extend_timeout(void);

// Saved execution timer budget (ms) for this thread while paused during a parked write or busy receive().
typedef struct {
    uint64_t remaining_ms;
    bool active;
} rapira_timer;
// Return values of rapira_timer_pause().
enum {
    RAPIRA_TIMER_UNARMED = 0,
    RAPIRA_TIMER_PAUSED = 1,
    RAPIRA_TIMER_EXPIRED = 2,
};
// Stops the timer and writes its remaining budget to saved. Returns
// RAPIRA_TIMER_PAUSED when time remains, RAPIRA_TIMER_EXPIRED when a positive
// timeout already hit zero, or RAPIRA_TIMER_UNARMED when no timeout is active.
int rapira_timer_pause(rapira_timer *saved);
// Arms the timer again with the value that rapira_timer_pause saved.
void rapira_timer_resume(const rapira_timer *saved);
// Returns the remaining time in saved, in nanoseconds.
uint64_t rapira_timer_remaining_ns(const rapira_timer *saved);
// Arms the timer again with remaining_ns nanoseconds (at least 1 s when > 0 ms, or timed_out when < 1 ms).
void rapira_timer_resume_ns(uint64_t remaining_ns);
// Returns true when EG(timed_out) is set on this PHP thread.
bool rapira_timed_out(void);
// Records the initial timeout deadline after PHP arms max_execution_time in RINIT.
void rapira_timer_record_deadline(void);

// Watchdog slot registration and interrupt hooks (rapira_watchdog.c).
void rapira_watchdog_register(size_t slot);
void rapira_watchdog_unregister(size_t slot);
void rapira_watchdog_interrupt(size_t slot);
void rapira_watchdog_clear(size_t slot);
void rapira_watchdog_shutdown(void);

// The worker maps rapira_config::Mode to these values.
enum {
    RAPIRA_MODE_CLASSIC = 0,
    RAPIRA_MODE_WORKER = 1,
    RAPIRA_MODE_DISPATCHER = 2,
};

// Each plugin defines one record and sets its classes during MINIT.
typedef struct {
    zend_class_entry *dispatcher;
    zend_class_entry *info;
} rapira_plugin;

void rapira_set_startup_ini_entry(const char *name, size_t name_len,
                                  const char *value, size_t value_len);
void rapira_set_opcache_restart_hook(void (*hook)(int reason));
bool rapira_process_init(int expected_threads);
void rapira_process_shutdown(bool module_started);
// Each PHP thread calls start before its first request and end after its last request.
void rapira_thread_start(int mode, const rapira_plugin *plugin,
                         const char *name, size_t name_len);
void rapira_thread_end(void);
void rapira_set_dispatcher(int mode, const rapira_plugin *plugin,
                           const char *name, size_t name_len);
int rapira_current_mode(void);
// Gives shared handlers to a plugin's Dispatcher and DispatcherInfo classes.
void rapira_plugin_wire(const rapira_plugin *plugin);
// Plugin lifecycle hooks installed by the engine before MINIT. Any callback may
// be NULL. rshutdown runs from PHP_RSHUTDOWN to release ZEND_TLS memos; forget
// runs from rapira_request_shutdown after a bailout to clear memos without a
// dtor.
typedef struct {
    void (*register_classes)(void);
    void (*rshutdown)(void);
    void (*forget)(void);
} rapira_plugin_hooks;

// The engine sets these hooks before MINIT registers the plugin classes.
extern const rapira_plugin_hooks *rapira_plugins;
extern size_t rapira_plugin_count;

// Return values of rapira_rs_handle_request (worker/mod.rs).
enum {
    RAPIRA_HANDLE_STOP = 0,
    RAPIRA_HANDLE_CONTINUE = 1,
    RAPIRA_HANDLE_RECYCLE = 2,
};

// Return values of the request shims in module.c.
enum { RAPIRA_OK = 0, RAPIRA_BAILOUT = 1, RAPIRA_THROW = 3 };

// RSHUTDOWN releases the memoized plugin Dispatcher (rapira_dispatcher.c).
void rapira_dispatcher_release(void);
// Clears the memo without a dtor when a bailout in RSHUTDOWN skipped the release.
void rapira_dispatcher_forget(void);

// Rust callbacks.
extern void rapira_rs_finish_response(bool flush_failed);
bool rapira_flush_failed(void);
extern void rapira_rs_env_clear(void);
char *rapira_sapi_getenv(const char *name, size_t name_len);
void rapira_env_install(void);

// Held unit handle stored at offset 0 before zend_object std (HeldPtr in work.rs).
typedef struct {
    void *words[2];
} rapira_held;

static zend_always_inline rapira_held *rapira_held_of(zend_object *obj) {
    return (rapira_held *)((char *)obj - obj->handlers->offset);
}

extern void rapira_rs_held_drop(rapira_held *held);

// Shared C prefix for every dispatcher unit class (HTTP Exchange and gRPC calls).
typedef struct {
    rapira_held held;
    zval memos[2];
    zend_object std;
} rapira_unit_obj;
ZEND_STATIC_ASSERT(offsetof(rapira_unit_obj, held) == 0,
                   "the held word must be the first field of rapira_unit_obj");

static zend_always_inline rapira_unit_obj *rapira_unit_from(zend_object *obj) {
    return (rapira_unit_obj *)((char *)obj - offsetof(rapira_unit_obj, std));
}

// C data sits before zend_object std.
// https://www.zend.com/resources/php-extensions/embedding-c-data-into-php-objects
typedef struct {
    zend_long pending;
    zend_long active;
    zend_object std;
} rapira_dispatcher_info_obj;

// Outcome state of a host-created Rapira\Internal\Future object.
enum {
    RAPIRA_FUTURE_PENDING = 0,
    RAPIRA_FUTURE_RESOLVED = 1,
    RAPIRA_FUTURE_REJECTED = 2,
};

// Return codes of rapira_rs_future_await (future.rs).
enum {
    RAPIRA_FUTURE_AWAIT_RESOLVED = 0,
    RAPIRA_FUTURE_AWAIT_REJECTED = 1,
    RAPIRA_FUTURE_AWAIT_TIMEOUT = 2,
    RAPIRA_FUTURE_AWAIT_INTERRUPTED = 3,
};

// Fat-pointer slot mirroring Rust FuturePtr(Option<NonNull<dyn ErasedFuture>>).
// zend_object_alloc zeroes the prefix, so a fresh object holds None.
typedef struct {
    void *words[2];
} rapira_future_handle;

typedef struct {
    rapira_future_handle handle;
    zval memo;
    uint8_t state;
    zend_object std;
} rapira_future_obj;

static zend_always_inline rapira_future_obj *
rapira_future_from(zend_object *obj) {
    return (rapira_future_obj *)((char *)obj -
                                 offsetof(rapira_future_obj, std));
}

// Initializes rv as a pending Rapira\Internal\Future and returns its handle
// slot for Rust to write the Arc fat pointer into.
rapira_future_handle *rapira_future_init_pending(zval *rv);
// Initializes rv as an already-resolved Rapira\Internal\Future and returns its
// memo zval for the caller to populate.
zval *rapira_future_init_resolved(zval *rv);

extern bool rapira_rs_future_is_complete(const rapira_future_handle *handle);
extern int rapira_rs_future_await(rapira_future_handle *handle,
                                  int64_t timeout_us, zval *memo,
                                  zend_class_entry **ex_ce);
extern void rapira_rs_future_drop(rapira_future_handle *handle);

extern zend_class_entry *rapira_ce_throwable;
extern zend_class_entry *rapira_ce_work;
extern zend_class_entry *rapira_ce_dispatcher;
extern zend_class_entry *rapira_ce_dispatcher_info;
extern zend_class_entry *rapira_ce_future;
extern zend_class_entry *rapira_ce_internal_future;
extern zend_class_entry *rapira_ce_log_level;
extern zend_class_entry *rapira_ce_mode;
extern zend_class_entry *rapira_ce_closed_exception;
extern zend_class_entry *rapira_ce_timeout_exception;
extern zend_class_entry *rapira_ce_work_discarded_exception;
extern zend_class_entry *rapira_ce_no_dispatcher_error;
extern zend_class_entry *rapira_ce_not_in_worker_mode_error;
extern zend_class_entry *rapira_ce_already_finalized_error;
extern zend_class_entry *rapira_ce_no_client_error;
extern zend_class_entry *rapira_ce_tls;
extern zend_class_entry *rapira_ce_inet_address;
extern zend_class_entry *rapira_ce_unix_address;
extern zend_class_entry *rapira_ce_otel_scope;
extern zend_class_entry *rapira_ce_otel_span_kind;
extern zend_class_entry *rapira_ce_otel_status_code;
extern zend_class_entry *rapira_ce_otel_status;
extern zend_class_entry *rapira_ce_otel_event;
extern zend_class_entry *rapira_ce_otel_link;
extern zend_class_entry *rapira_ce_otel_span;

zend_object *rapira_object_create(zend_class_entry *ce);
void rapira_register_classes(void);
void rapira_register_future_classes(void);
void rapira_register_otel_classes(void);
extern void rapira_rs_otel_export_span(zend_object *span);
bool rapira_address_arg(zval *zv, uint32_t num);
static zend_always_inline void
rapira_prop_str_or_null(zend_class_entry *ce, zend_object *obj,
                        const char *name, size_t name_len, zend_string *value) {
    if (value) {
        zend_update_property_str(ce, obj, name, name_len, value);
    } else {
        zend_update_property_null(ce, obj, name, name_len);
    }
}
static zend_always_inline void
rapira_prop_obj_or_null(zend_class_entry *ce, zend_object *obj,
                        const char *name, size_t name_len, zval *value) {
    if (value) {
        zend_update_property(ce, obj, name, name_len, value);
    } else {
        zend_update_property_null(ce, obj, name, name_len);
    }
}
void rapira_unit_wire(zend_class_entry *ce);
void rapira_install_request_hooks(void);

#if PHP_VERSION_ID >= 80500
void rapira_vfs_minit(void);
void rapira_vfs_thread_init(void);
const char *rapira_vfs_get_cwd(size_t *len);
void rapira_vfs_set_cwd_from_script(const char *script_path);
zend_stat_t *rapira_vfs_get_stat(void);
#endif

// Shared Dispatcher, DispatcherInfo, and Work method implementations.
ZEND_FUNCTION(rapira_sapi_dispatcher_name);
ZEND_FUNCTION(rapira_sapi_receive);
ZEND_FUNCTION(rapira_sapi_try_receive);
ZEND_FUNCTION(rapira_sapi_get_info);
ZEND_FUNCTION(rapira_sapi_pending_count);
ZEND_FUNCTION(rapira_sapi_active_count);
ZEND_FUNCTION(rapira_sapi_is_finalized);
ZEND_FUNCTION(rapira_sapi_is_cancelled);
ZEND_FUNCTION(rapira_sapi_dispatcher_construct);
ZEND_FUNCTION(rapira_sapi_host_created);

#define RAPIRA_RETURN_THROWS_UNLESS(call, what)                                \
    do {                                                                       \
        if (!(call)) {                                                         \
            if (!EG(exception)) {                                              \
                zend_throw_error(NULL, "%s failed", what);                     \
            }                                                                  \
            RETURN_THROWS();                                                   \
        }                                                                      \
    } while (0)

static zend_always_inline rapira_dispatcher_info_obj *
rapira_dispatcher_info_from(zend_object *obj) {
    return (rapira_dispatcher_info_obj *)((char *)obj -
                                          offsetof(rapira_dispatcher_info_obj,
                                                   std));
}

#endif // RAPIRA_SAPI_H
