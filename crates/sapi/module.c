#include "rapira_sapi.h"

#include <Zend/zend_atomic.h>
#include <main/php_content_types.h>

// True while rapira_run_handler runs the handler and its shutdown functions.
ZEND_TLS bool rapira_in_handler = false;

// Discard the original buffer and headers that PHP sends when an output handler throws.
ZEND_TLS bool rapira_finishing = false;

// A shutdown warning can replace the last PHP error before the response ends.
ZEND_TLS bool rapira_had_fatal = false;

bool rapira_flush_failed(void) {
    return rapira_finishing && EG(exception) != NULL;
}

// php_handle_aborted_connection (main.c:2722) longjmps past Rust's
// catch_unwind. In worker mode a bailout runs the boot again, so the abort ends
// only the unit. The handler stops as on exit(), and the teardown drops the
// output. Skip client-abort handling when a timeout already fired so Zend
// raises its timeout error instead of UnwindExit or PHP_CONNECTION_ABORTED.
static void rapira_abort_connection(void) {
    if (rapira_timed_out()) {
        return;
    }
    if (rapira_current_mode() != RAPIRA_MODE_WORKER) {
        php_handle_aborted_connection();
    } else {
        PG(connection_status) = PHP_CONNECTION_ABORTED;
        php_output_set_status(PHP_OUTPUT_DISABLED);
        if (rapira_in_handler && !PG(ignore_user_abort) && !EG(exception) &&
            EG(current_execute_data) != NULL) {
            zend_throw_unwind_exit();
        }
    }
}

extern size_t rapira_rs_ub_write(const char *str, size_t len, bool *aborted);
size_t rapira_ub_write(const char *str, size_t len) {
    // Discard the write that triggered a failed header callback.
    if (EG(exception) != NULL && (rapira_finishing || !SG(headers_sent))) {
        return len;
    }
    bool aborted = false;
    size_t written = rapira_rs_ub_write(str, len, &aborted);
    if (aborted) {
        rapira_abort_connection();
    }
    return written;
}

// Runs sapi_send_headers() and client-abort handling in C so neither a
// header_register_callback() bailout nor php_handle_aborted_connection() can
// longjmp across a Rust catch_unwind frame.
extern bool rapira_rs_flush(void);
void rapira_flush(void *server_context) {
    // During automatic buffer cleanup, classic mode has no PHP frame and
    // worker mode sets rapira_finishing. Shutdown callbacks have a PHP frame.
    if (server_context == NULL || EG(exception) != NULL || rapira_had_fatal ||
        rapira_finishing || EG(current_execute_data) == NULL) {
        return;
    }
    if (!SG(headers_sent)) {
        if (sapi_send_headers() == FAILURE || EG(exception) != NULL) {
            return;
        }
    }
    if (!rapira_rs_flush()) {
        rapira_abort_connection();
    }
}

// Sets the flag on a bailout and closes the observer frames the longjmp skips.
#define RAPIRA_GUARD(stmt, flag, base)                                         \
    zend_try { stmt; }                                                         \
    zend_catch {                                                               \
        (flag) = RAPIRA_BAILOUT;                                               \
        rapira_observer_end_to(base);                                          \
    }                                                                          \
    zend_end_try()

static bool rapira_report_uncaught(bool call_handler);

PHP_FUNCTION(rapira_finish_request) {
    ZEND_PARSE_PARAMETERS_NONE();
    if (rapira_current_mode() == RAPIRA_MODE_DISPATCHER) {
        // Without this check it would flush the app ob buffers into the log.
        zend_throw_error(
            NULL, "rapira_finish_request() is not available in dispatcher "
                  "mode; finalize the unit that receive() returned");
        RETURN_THROWS();
    }
    rapira_finishing = true;
    zend_try {
        php_output_end_all();
        if (!EG(exception)) {
            php_header();
        }
    }
    zend_catch {
        rapira_finishing = false;
        rapira_rs_finish_response(true);
        zend_bailout();
    }
    zend_end_try();
    bool failed = rapira_flush_failed();
    rapira_finishing = false;
    rapira_rs_finish_response(failed);
    if (failed) {
        if (!zend_is_unwind_exit(EG(exception)) &&
            !zend_is_graceful_exit(EG(exception))) {
            rapira_report_uncaught(false);
        }
        // Let the VM release the handler frame and its arguments.
        if (!EG(exception)) {
            zend_throw_unwind_exit();
        }
        RETURN_THROWS();
    }
    RETURN_TRUE;
}

// The boot thread caches the Filter and IMAP modules after MINIT. Each worker calls RSHUTDOWN to clear their request data.
static const zend_module_entry *worker_modules[2];

static void rapira_modules_request(bool startup) {
    for (size_t i = 0; i < sizeof(worker_modules) / sizeof(worker_modules[0]);
         i++) {
        const zend_module_entry *module = worker_modules[i];
        if (!module) {
            continue;
        }
        if (startup && module->request_startup_func) {
            // A RINIT failure is fatal in php-src because zend_activate_modules calls exit(1).
            if (module->request_startup_func(
                    module->type, module->module_number) == FAILURE) {
                zend_error(E_WARNING, "request_startup() for %s module failed",
                           module->name);
                zend_bailout();
            }
        } else if (!startup && module->request_shutdown_func) {
            module->request_shutdown_func(module->type, module->module_number);
        }
    }
}

// Closes only the frames above base because end_all() would also close the
// resident frames.
static void rapira_observer_end_to(zend_execute_data *base) {
    if (!ZEND_OBSERVER_ENABLED) {
        return;
    }
    zend_execute_data *orig = EG(current_execute_data);
    while (EG(current_observed_frame) && EG(current_observed_frame) != base) {
        EG(current_execute_data) = EG(current_observed_frame);
        zend_observer_fcall_end_prechecked(EG(current_observed_frame), NULL);
    }
    EG(current_execute_data) = orig;
}

// Per-unit execution time budget in seconds; -1 means not captured yet.
ZEND_TLS zend_long rapira_unit_timeout = -1;
// True when the Windows timer queue timer is armed for rapira_unit_timeout.
ZEND_TLS bool rapira_timer_armed = false;
// GetTickCount64() timestamp when zend_set_timeout armed the timer.
ZEND_TLS uint64_t rapira_timer_armed_ms = 0;
// Estimated deadline (ms) for the active timeout; 0 when no timeout is active.
ZEND_TLS uint64_t rapira_timeout_deadline_ms = 0;
// Timeout value (seconds) corresponding to rapira_timeout_deadline_ms.
ZEND_TLS zend_long rapira_last_timeout_seconds = 0;

// zend_unset_timeout() is guarded because it calls zend_error_noreturn on API error.
static void rapira_safe_unset_timeout(void) {
    zend_try { zend_unset_timeout(); }
    zend_end_try();
}

static void rapira_safe_set_timeout(zend_long seconds) {
    zend_try { zend_set_timeout(seconds, false); }
    zend_end_try();
}

bool rapira_timed_out(void) { return zend_atomic_bool_load_ex(&EG(timed_out)); }

static void rapira_mark_timed_out(void) {
    zend_atomic_bool_store_ex(&EG(timed_out), true);
    zend_atomic_bool_store_ex(&EG(vm_interrupt), true);
}

static void rapira_clear_timer_tls(void) {
    rapira_timer_armed = false;
    rapira_timer_armed_ms = 0;
    rapira_timeout_deadline_ms = 0;
    rapira_last_timeout_seconds = 0;
}

static void rapira_capture_unit_timeout(void) {
    if (rapira_unit_timeout < 0) {
        zend_long limit = EG(timeout_seconds);
        rapira_unit_timeout = limit > 0 ? limit : 0;
    }
}

// zend_unset_timeout does not stop the timer when EG(timeout_seconds) is 0, so
// clear it cleanly before parking. Leave EG(timed_out) untouched when a timeout
// is already pending.
void rapira_receive_untimed(void) {
    if (rapira_timed_out()) {
        return;
    }
    rapira_capture_unit_timeout();
    if (rapira_timer_armed || EG(timeout_seconds) != 0) {
        rapira_safe_unset_timeout();
        EG(timeout_seconds) = 0;
        rapira_clear_timer_tls();
    }
}

static void rapira_arm_timeout(zend_long limit) {
    if (limit <= 0) {
        return;
    }
    // Skip redundant DeleteTimerQueueTimer/CreateTimerQueueTimer churn on fast requests
    // until at least 1% of the budget (capped at 100 ms) has elapsed.
    uint64_t now_ms = GetTickCount64();
    uint64_t rearm_ms = limit > 10 ? 100ULL : (uint64_t)limit * 10ULL;
    if (rapira_timer_armed && EG(timeout_seconds) == limit &&
        rapira_last_timeout_seconds == limit &&
        (now_ms - rapira_timer_armed_ms) < rearm_ms) {
        return;
    }
    // zend_set_timeout() clears EG(timed_out) after deleting the old timer, so unset first
    // and bail out if the timer queue callback already fired.
    rapira_safe_unset_timeout();
    if (rapira_timed_out()) {
        rapira_clear_timer_tls();
        return;
    }
    rapira_safe_set_timeout(limit);
    rapira_timer_armed = true;
    rapira_timer_armed_ms = now_ms;
    rapira_timeout_deadline_ms = now_ms + (uint64_t)limit * 1000ULL;
    rapira_last_timeout_seconds = limit;
}

// Re-arms the execution timer when entering a queued unit.
void rapira_receive_timed(void) {
    if (rapira_timed_out()) {
        return;
    }
    rapira_capture_unit_timeout();
    if (rapira_unit_timeout == 0) {
        rapira_receive_untimed();
        return;
    }
    rapira_arm_timeout(rapira_unit_timeout);
}

// Refreshes the Windows timer on multi-unit progress without overwriting a live
// set_time_limit() change or clearing a pending EG(timed_out).
void rapira_extend_timeout(void) {
    if (rapira_timed_out()) {
        return;
    }
    zend_long limit = EG(timeout_seconds);
    if (limit <= 0) {
        return;
    }
    rapira_arm_timeout(limit);
}

int rapira_timer_pause(rapira_timer *saved) {
    if (EG(timeout_seconds) <= 0) {
        return RAPIRA_TIMER_UNARMED;
    }
    if (rapira_timed_out()) {
        rapira_clear_timer_tls();
        return RAPIRA_TIMER_EXPIRED;
    }
    uint64_t remaining_ms;
    if (EG(timeout_seconds) != rapira_last_timeout_seconds ||
        rapira_timeout_deadline_ms == 0) {
        remaining_ms = (uint64_t)EG(timeout_seconds) * 1000ULL;
    } else {
        uint64_t now_ms = GetTickCount64();
        if (now_ms >= rapira_timeout_deadline_ms) {
            rapira_safe_unset_timeout();
            rapira_mark_timed_out();
            rapira_clear_timer_tls();
            return RAPIRA_TIMER_EXPIRED;
        }
        remaining_ms = rapira_timeout_deadline_ms - now_ms;
    }
    rapira_safe_unset_timeout();
    if (rapira_timed_out()) {
        rapira_clear_timer_tls();
        return RAPIRA_TIMER_EXPIRED;
    }
    saved->remaining_ms = remaining_ms;
    saved->active = true;
    rapira_clear_timer_tls();
    return RAPIRA_TIMER_PAUSED;
}

uint64_t rapira_timer_remaining_ns(const rapira_timer *saved) {
    if (!saved->active || saved->remaining_ms == 0) {
        return 0;
    }
    if (saved->remaining_ms > UINT64_MAX / 1000000ULL) {
        return UINT64_MAX;
    }
    return saved->remaining_ms * 1000000ULL;
}

void rapira_timer_resume_ns(uint64_t remaining_ns) {
    // Force the next unit to re-arm its full budget after a paused wait.
    rapira_clear_timer_tls();
    if (remaining_ns == 0 || rapira_timed_out()) {
        return;
    }
    uint64_t remaining_ms = remaining_ns / 1000000ULL;
    if (remaining_ms == 0) {
        // Sub-millisecond handover (such as 1 ns) exhausts the Windows wall budget immediately.
        rapira_mark_timed_out();
        return;
    }
    uint64_t ceil_u64 = (remaining_ms + 999ULL) / 1000ULL;
    if (ceil_u64 > (uint64_t)ZEND_LONG_MAX) {
        ceil_u64 = (uint64_t)ZEND_LONG_MAX;
    }
    zend_long ceil_secs = (zend_long)ceil_u64;
    if (ceil_secs < 1) {
        ceil_secs = 1;
    }
    uint64_t now_ms = GetTickCount64();
    rapira_safe_unset_timeout();
    if (rapira_timed_out()) {
        rapira_clear_timer_tls();
        return;
    }
    zend_long saved_limit = EG(timeout_seconds);
    rapira_safe_set_timeout(ceil_secs);
    if (saved_limit > 0) {
        EG(timeout_seconds) = saved_limit;
    }
    rapira_timeout_deadline_ms = now_ms + remaining_ms;
    rapira_last_timeout_seconds = EG(timeout_seconds);
}

void rapira_timer_resume(const rapira_timer *saved) {
    rapira_clear_timer_tls();
    if (!saved->active || saved->remaining_ms == 0) {
        return;
    }
    rapira_timer_resume_ns(rapira_timer_remaining_ns(saved));
}

// Windows Zend execution timers always run on a Win32 timer queue wall clock.
// Record the RINIT deadline so classic mode and boot scripts can pause timers cleanly.
void rapira_timer_record_deadline(void) {
    if (EG(timeout_seconds) > 0) {
        uint64_t now_ms = GetTickCount64();
        rapira_timeout_deadline_ms =
            now_ms + (uint64_t)EG(timeout_seconds) * 1000ULL;
        rapira_last_timeout_seconds = EG(timeout_seconds);
    } else {
        rapira_timeout_deadline_ms = 0;
        rapira_last_timeout_seconds = 0;
    }
}

// Resets the per-request state as php_request_startup() does because the worker path skips it.
static void rapira_request_init(void) {
    PG(connection_status) = PHP_CONNECTION_NORMAL;
    PG(header_is_being_sent) = 0;
    // A fatal error can leave these flags set, which breaks later URL opens and error logging.
    PG(in_error_log) = false;
    PG(in_user_include) = false;
    // init_compiler clears this per cycle (zend_compile.c:461), not per unit.
    CG(unclean_shutdown) = false;

    rapira_receive_timed();

    if (PG(expose_php)) {
        // php_version() is the version string of the loaded PHP DLL.
        char line[128];
        int len =
            slprintf(line, sizeof(line), "X-Powered-By: PHP/%s", php_version());
        sapi_add_header(line, len, 1);
    }

    // From PHP 8.6, output_handler is a zend_string*, and an empty value is NULL.
#if PHP_VERSION_ID >= 80600
    if (PG(output_handler)) {
        zval oh;
        ZVAL_STR_COPY(&oh, PG(output_handler));
#else
    if (PG(output_handler) && PG(output_handler)[0]) {
        zval oh;
        ZVAL_STRING(&oh, PG(output_handler));
#endif
        php_output_start_user(&oh, 0, PHP_OUTPUT_HANDLER_STDFLAGS);
        zval_ptr_dtor(&oh);
    } else if (PG(output_buffering)) {
        php_output_start_user(
            NULL, PG(output_buffering) > 1 ? PG(output_buffering) : 0,
            PHP_OUTPUT_HANDLER_STDFLAGS);
    } else if (PG(implicit_flush)) {
        php_output_set_implicit_flush(1);
    }
}

// php_hash_environment re-arms CG(auto_globals) per request; the per-unit path skips it.
static void rapira_activate_auto_globals(void) {
    zend_auto_global *auto_global = NULL;
    zend_string *_env = ZSTR_KNOWN(ZEND_STR_AUTOGLOBAL_ENV);

    // Skip $_ENV because its create callback destroys the array before checking variables_order.
    ZEND_HASH_MAP_FOREACH_PTR(CG(auto_globals), auto_global) {
        if (auto_global->name == _env) {
            continue;
        }
        auto_global->armed =
            ((auto_global->jit || auto_global->auto_global_callback) != 0);
    }
    ZEND_HASH_FOREACH_END();

    // Rebuild callback-backed superglobals now; a false return clears armed.
    ZEND_HASH_MAP_FOREACH_PTR(CG(auto_globals), auto_global) {
        if (auto_global->name == _env) {
            continue;
        }
        if (auto_global->auto_global_callback) {
            auto_global->armed =
                auto_global->auto_global_callback(auto_global->name);
        }
    }
    ZEND_HASH_FOREACH_END();
}
#ifdef HAVE_PHP_SESSION
// A bailout of a save handler must reach the catch of the caller, so this function has no zend_try.
static void rapira_reset_session(void) {
    if (PS(session_status) == php_session_active) {
        php_session_flush(true); // Write and close the active session.
    }
    if (!Z_ISUNDEF(PS(http_session_vars))) {
        zval_ptr_dtor(&PS(http_session_vars));
        ZVAL_UNDEF(&PS(http_session_vars));
    }
    if (PS(mod_data) || PS(mod_user_implemented)) {
        PS(mod)->s_close(&PS(mod_data));
    }
    if (PS(id)) {
        zend_string_release_ex(PS(id), false);
        PS(id) = NULL;
    }
    if (PS(session_vars)) {
        zend_string_release_ex(PS(session_vars), false);
        PS(session_vars) = NULL;
    }
    if (PS(session_started_filename)) {
        zend_string_release(PS(session_started_filename));
        PS(session_started_filename) = NULL;
        PS(session_started_lineno) = 0;
    }
    PS(session_status) =
        (PS(mod) && PS(serializer)) ? php_session_none : php_session_disabled;
    // php_rinit_session_globals() resets these per request, and the worker path skips RINIT.
    PS(mod_user_is_open) = false;
    PS(in_save_handler) = false;
    PS(set_handler) = false;
    // A cookie-sourced id clears it (session.c:1564) and only RINIT restores it.
    PS(define_sid) = true;
}
#else
static void rapira_reset_session(void) {}
#endif

static void rapira_reset_super_global(void) {
    zval *files = &PG(http_globals)[TRACK_VARS_FILES];
    zval_ptr_dtor(files);
    ZVAL_UNDEF(files);
    // $_SESSION may be IS_INDIRECT; only _del_ind follows the indirection.
    zend_hash_str_del_ind(&EG(symbol_table), "_SESSION",
                          sizeof("_SESSION") - 1);
}

// A pending throw is uncaught. With call_handler, the user exception handler
// gets it first. Returns true when a fatal record was produced. In PHP 8.4+,
// exit() and die() land in EG(exception), and this function clears them.
static bool rapira_report_uncaught(bool call_handler) {
    if (!EG(exception)) {
        return false;
    }
    if (zend_is_unwind_exit(EG(exception)) ||
        zend_is_graceful_exit(EG(exception))) {
        zend_clear_exception();
        return false;
    }
    if (call_handler) {
        zend_try_exception_handler();
        if (!EG(exception)) {
            return false;
        }
    }
    // Clear rapira_in_handler so display_errors output on an aborted client does not
    // inject UnwindExit after EG(exception) is cleared.
    bool was_in_handler = rapira_in_handler;
    rapira_in_handler = false;
    zend_exception_error(EG(exception), E_ERROR);
    rapira_in_handler = was_in_handler;
    return true;
}

int rapira_run_handler(zend_fcall_info *fci, zend_fcall_info_cache *fcc) {
    int outcome = RAPIRA_OK;
    zval retval;
    ZVAL_UNDEF(&retval);
    fci->retval = &retval;

    zend_execute_data *observed_base = EG(current_observed_frame);
    rapira_in_handler = true;
    RAPIRA_GUARD(
        {
            zend_call_function(fci, fcc);
            zval_ptr_dtor(&retval);
        },
        outcome, observed_base);

    // The guard catches a bailout from the user exception handler.
    RAPIRA_GUARD(
        if (rapira_report_uncaught(true)) { outcome = RAPIRA_THROW; }, outcome,
        observed_base);

    // Clear stale timed_out after a timeout bailout so shutdown functions do not abort immediately.
    zend_atomic_bool_store_ex(&EG(timed_out), false);

    // A destructor sweep per unit would run __destruct on live objects.
    php_call_shutdown_functions();
    rapira_observer_end_to(observed_base);
    RAPIRA_GUARD(
        if (rapira_report_uncaught(true)) { outcome = RAPIRA_THROW; }, outcome,
        observed_base);
    // The table release frees closure captures, which can run __destruct.
    php_free_shutdown_functions();
    rapira_observer_end_to(observed_base);

    // Clear any remaining exception before the next step.
    RAPIRA_GUARD(
        if (EG(exception)) { zend_clear_exception(); }, outcome, observed_base);

    gc_protect(false); // _zend_bailout can leave it engaged.
    rapira_in_handler = false;

    if (CG(unclean_shutdown)) {
        outcome = RAPIRA_BAILOUT;
        rapira_observer_end_to(observed_base);
    }
    return outcome;
}

int rapira_request_activate(void) {
    int outcome = RAPIRA_OK;
    zend_execute_data *observed_base = EG(current_observed_frame);
    RAPIRA_GUARD(
        {
            php_output_activate();
            sapi_activate();
            rapira_modules_request(true);
            rapira_request_init();
            rapira_reset_super_global();
            rapira_activate_auto_globals();
        },
        outcome, observed_base);

    if (outcome == RAPIRA_BAILOUT) {
        gc_protect(false);
    }

    return outcome;
}

// sapi_activate resets the slot with no release (SAPI.c), so it leaks per unit.
static void rapira_release_header_callback(void) {
#if PHP_VERSION_ID >= 80600
    if (ZEND_FCC_INITIALIZED(SG(send_header_fcc))) {
        zend_fcc_dtor(&SG(send_header_fcc));
    }
#else
    if (!Z_ISUNDEF(SG(callback_func))) {
        zval_ptr_dtor(&SG(callback_func));
        ZVAL_UNDEF(&SG(callback_func));
    }
#endif
}

// PHP can keep another reference to this stream through get_resources().
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/SAPI.c#L472-L477
static void rapira_release_body(void) {
    if (SG(request_info).request_body) {
        zend_resource *body = SG(request_info).request_body->res;
        SG(request_info).request_body = NULL;
        zend_list_delete(body);
    }
}

// Per-request SAPI teardown (main/main.c:1985,2002,2031).
int rapira_request_teardown(void) {
    int outcome = RAPIRA_OK;
    zend_execute_data *observed_base = EG(current_observed_frame);
    zend_atomic_bool_store_ex(&EG(timed_out), false);

    rapira_finishing = true;
    RAPIRA_GUARD(
        {
            php_output_end_all();
            if (!EG(exception)) {
                php_header();
            }
        },
        outcome, observed_base);
    bool failed = rapira_flush_failed();
    rapira_finishing = false;
    // Write the session before sealing the response so follow-up client requests see the update.
    RAPIRA_GUARD(rapira_reset_session(), outcome, observed_base);
    rapira_rs_finish_response(failed || outcome == RAPIRA_BAILOUT);
    // Report uncaught exceptions from teardown flush or save handler after the seal.
    RAPIRA_GUARD(
        if (rapira_report_uncaught(false) && outcome == RAPIRA_OK) {
            outcome = RAPIRA_THROW;
        },
        outcome, observed_base);
    RAPIRA_GUARD(rapira_modules_request(false), outcome, observed_base);
    RAPIRA_GUARD(php_output_deactivate(), outcome, observed_base);
    RAPIRA_GUARD(rapira_release_header_callback(), outcome, observed_base);
    if (SG(request_info).request_body) {
        RAPIRA_GUARD(rapira_release_body(), outcome, observed_base);
    }
    RAPIRA_GUARD(sapi_deactivate(), outcome, observed_base);

    // Releasing an exception can run a destructor that opens php://input.
    if (EG(exception)) {
        RAPIRA_GUARD(
            {
                zend_clear_exception();
                rapira_release_body();
                if (SG(request_info).content_type_dup) {
                    efree(SG(request_info).content_type_dup);
                    SG(request_info).content_type_dup = NULL;
                }
            },
            outcome, observed_base);
    }

    gc_protect(false);

    // unbind_server_context (context.rs) clears the other request_info pointers.
    SG(request_info).current_user = NULL;
    SG(request_info).content_type_dup = NULL;

    return outcome;
}

// A last error that stays set keeps objects alive and fails the assertion in core_globals_dtor.
void rapira_clear_last_error(void) {
    if (PG(last_error_message)) {
        PG(last_error_type) = 0;
        PG(last_error_lineno) = 0;
        zend_string_release(PG(last_error_message));
        PG(last_error_message) = NULL;

        if (PG(last_error_file)) {
            zend_string_release(PG(last_error_file));
            PG(last_error_file) = NULL;
        }
    }
#if PHP_VERSION_ID >= 80500
    zend_try {
        zval_ptr_dtor(&EG(last_fatal_error_backtrace));
        ZVAL_UNDEF(&EG(last_fatal_error_backtrace));
    }
    zend_catch { ZVAL_UNDEF(&EG(last_fatal_error_backtrace)); }
    zend_end_try();
#endif
}

// Writes a permanent global INI override during MINIT.
// https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_ini.c#L144-L171
void rapira_set_startup_ini_entry(const char *name, size_t name_len,
                                  const char *value, size_t value_len) {
    zend_string *val = zend_string_init_interned(value, value_len, true);
    HashTable *cfg = php_ini_get_configuration_hash();
    if (cfg != NULL) {
        zval v;
        ZVAL_INTERNED_STR(&v, val);
        zend_hash_str_update(cfg, name, name_len, &v);
    }
    zend_ini_entry *entry =
        zend_hash_str_find_ptr(EG(ini_directives), name, name_len);
    if (entry != NULL) {
        if (entry->on_modify) {
            entry->on_modify(entry, val, entry->mh_arg1, entry->mh_arg2,
                             entry->mh_arg3, ZEND_INI_STAGE_STARTUP);
        }
        if (entry->value != NULL) {
            zend_string_release_ex(entry->value, true);
        }
        entry->value = val;
        entry->orig_value = NULL;
        entry->modified = false;
    }
}

void rapira_set_opcache_restart_hook(void (*hook)(int reason)) {
    zend_accel_schedule_restart_hook = hook;
}

// Start TSRM before Zend signal handling and SAPI startup.
bool rapira_process_init(int expected_threads) {
    if (!php_tsrm_startup_ex(expected_threads)) {
        return false;
    }
    rapira_tsrmls_cache_update();
    zend_signal_startup();
    return true;
}

static void (*rapira_orig_error_cb)(int type, zend_string *error_filename,
                                    const uint32_t error_lineno,
                                    zend_string *message) = NULL;
extern void rapira_rs_abort_stream(void);

static void rapira_error_cb(int type, zend_string *error_filename,
                            const uint32_t error_lineno, zend_string *message) {
    if ((type & E_FATAL_ERRORS) != 0) {
        rapira_had_fatal = true;
        // Keep fatal errors and shutdown output out of an open stream.
        rapira_rs_abort_stream();
    }
    rapira_orig_error_cb(type, error_filename, error_lineno, message);
}

void rapira_clear_had_fatal(void) { rapira_had_fatal = false; }

bool rapira_take_had_fatal(void) {
    bool fatal = rapira_had_fatal;
    rapira_had_fatal = false;
    return fatal;
}

// Only the thread that started TSRM can shut it down.
void rapira_process_shutdown(bool module_started) {
    rapira_watchdog_shutdown();
    if (zend_error_cb == rapira_error_cb) {
        zend_error_cb = rapira_orig_error_cb;
    }
    if (module_started) {
        php_module_shutdown();
    }
    sapi_shutdown();
    tsrm_shutdown();
}

static zend_function *rapira_opcache_function(const char *name) {
    const char *restrict_api =
        zend_ini_string(ZEND_STRL("opcache.restrict_api"), false);
    if (restrict_api != NULL && *restrict_api != '\0') {
        return NULL;
    }
    return zend_hash_str_find_ptr(CG(function_table), name, strlen(name));
}

int rapira_opcache_state(zend_long *last_restart) {
#ifdef ZEND_HAS_OOM
    if (ZEND_HAS_OOM()) {
        return -1;
    }
#endif
    zend_function *fn = rapira_opcache_function("opcache_get_status");
    if (fn == NULL) {
        return -1;
    }
    zval scripts, status;
    ZVAL_FALSE(&scripts);
    zend_fcall_info fci = {
        .size = sizeof(fci),
        .retval = &status,
        .params = &scripts,
        .param_count = 1,
    };
    ZVAL_UNDEF(&fci.function_name);
    zend_fcall_info_cache fcc = {.function_handler = fn};
    int state = -1;
    zend_try {
        if (zend_call_function(&fci, &fcc) == SUCCESS &&
            Z_TYPE(status) == IS_ARRAY &&
            !zend_hash_str_exists(Z_ARRVAL(status),
                                  ZEND_STRL("file_cache_only"))) {
            HashTable *ht = Z_ARRVAL(status);
            zval *on = zend_hash_str_find(ht, ZEND_STRL("opcache_enabled"));
            zval *pending =
                zend_hash_str_find(ht, ZEND_STRL("restart_pending"));
            zval *running =
                zend_hash_str_find(ht, ZEND_STRL("restart_in_progress"));
            zval *stats =
                zend_hash_str_find(ht, ZEND_STRL("opcache_statistics"));
            zval *last =
                stats != NULL && Z_TYPE_P(stats) == IS_ARRAY
                    ? zend_hash_str_find(Z_ARRVAL_P(stats),
                                         ZEND_STRL("last_restart_time"))
                    : NULL;
            state = (on != NULL && Z_TYPE_P(on) == IS_TRUE ? 1 : 0) |
                    (pending != NULL && Z_TYPE_P(pending) == IS_TRUE ? 2 : 0) |
                    (running != NULL && Z_TYPE_P(running) == IS_TRUE ? 4 : 0);
            *last_restart =
                last != NULL && Z_TYPE_P(last) == IS_LONG ? Z_LVAL_P(last) : 0;
        }
        zval_ptr_dtor(&status);
    }
    zend_catch { return -1; }
    zend_end_try();
    return state;
}

enum {
    RAPIRA_BODY_RAW = 0,
    RAPIRA_BODY_INPUT = 1,
    RAPIRA_BODY_FORM = 2,
};

// Zero-copy read-only body stream backed by Rust Bytes chunks (callbacks.rs).
extern void rapira_rs_buffer_form(void);
extern void *rapira_rs_body_open(uint8_t view, bool *no_buffer);
extern size_t rapira_rs_body_read(void *cursor, char *buf, size_t count);
extern int rapira_rs_body_seek(void *cursor, int64_t offset, int whence,
                               int64_t *newoffs);
extern size_t rapira_rs_body_len(const void *cursor);
extern void rapira_rs_body_drop(void *cursor);
extern const char *rapira_rs_authorization(void);
extern const char *rapira_rs_entrypoint_dir(void);

static ssize_t rapira_body_stream_write(php_stream *stream, const char *buf,
                                        size_t count) {
    (void)stream;
    (void)buf;
    (void)count;
    return -1;
}

static ssize_t rapira_body_stream_read(php_stream *stream, char *buf,
                                       size_t count) {
    size_t n = rapira_rs_body_read(stream->abstract, buf, count);
    if (n == 0 && count != 0) {
        stream->eof = 1;
    }
    return (ssize_t)n;
}

static int rapira_body_stream_close(php_stream *stream, int close_handle) {
    (void)close_handle;
    if (stream->abstract != NULL) {
        rapira_rs_body_drop(stream->abstract);
        stream->abstract = NULL;
    }
    return 0;
}

static int rapira_body_stream_flush(php_stream *stream) {
    (void)stream;
    return 0;
}

static int rapira_body_stream_seek(php_stream *stream, zend_off_t offset,
                                   int whence, zend_off_t *newoffs) {
    int64_t pos = -1;
    if (rapira_rs_body_seek(stream->abstract, (int64_t)offset, whence, &pos) !=
        0) {
        *newoffs = -1;
        return -1;
    }
    *newoffs = (zend_off_t)pos;
    stream->eof = 0;
    stream->fatal_error = 0;
    return 0;
}

static int rapira_body_stream_stat(php_stream *stream,
                                   php_stream_statbuf *ssb) {
    size_t len = rapira_rs_body_len(stream->abstract);
    if (len == 0) {
        return -1;
    }
    memset(ssb, 0, sizeof(php_stream_statbuf));
    ssb->sb.st_mode = 0444 | S_IFREG;
    ssb->sb.st_size = (zend_off_t)len;
    ssb->sb.st_nlink = 1;
    ssb->sb.st_rdev = (php_win32_ioutil_dev_t)-1;
    ssb->sb.st_dev = 0xC;
    ssb->sb.st_ino = 0;
    return 0;
}

static const php_stream_ops rapira_body_stream_ops = {
    rapira_body_stream_write,
    rapira_body_stream_read,
    rapira_body_stream_close,
    rapira_body_stream_flush,
    "MEMORY",
    rapira_body_stream_seek,
    NULL, // cast
    rapira_body_stream_stat,
    NULL, // set_option
};

static const php_stream_ops rapira_input_stream_ops = {
    rapira_body_stream_write,
    rapira_body_stream_read,
    rapira_body_stream_close,
    rapira_body_stream_flush,
    "Input",
    rapira_body_stream_seek,
    NULL, // cast
    rapira_body_stream_stat,
    NULL, // set_option
};

// Match the prefix lookup in sapi_read_post_data().
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/SAPI.c#L160-L179
static bool rapira_has_post_entry(const char *ct) {
    return zend_hash_str_find_ptr_lc(&SG(known_post_content_types), ct,
                                     strcspn(ct, ";, ")) != NULL;
}

// Register the PHP resource before Rust transfers the cursor to it.
static php_stream *rapira_open_body(const php_stream_ops *ops, uint8_t view) {
    php_stream *stream = php_stream_alloc(ops, NULL, 0, "rb");
    bool no_buffer = false;
    stream->abstract = rapira_rs_body_open(view, &no_buffer);
    if (!stream->abstract) {
        php_stream_close(stream);
        return NULL;
    }
    // Only an input with unread transport bytes needs PHP read-ahead.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/streams/streams.c#L678-L705
    if (no_buffer) {
        stream->flags |= PHP_STREAM_FLAG_NO_BUFFER;
    }
    return stream;
}

// SoapServer::handle() rewinds the SAPI stream before it opens php://input.
// https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/soap/soap.c#L1454-L1455
static void rapira_install_body(uint8_t view) {
    php_stream *stream = rapira_open_body(&rapira_body_stream_ops, view);
    if (stream) {
        stream->flags |= PHP_STREAM_FLAG_NO_FCLOSE;
        SG(request_info).request_body = stream;
    }
}

static const php_stream_wrapper *rapira_orig_php_wrapper = NULL;

// Serves php://input directly over the zero-copy body chunks with stat() support.
static php_stream *
rapira_php_stream_opener(php_stream_wrapper *wrapper, const char *path,
                         const char *mode, int options,
                         zend_string **opened_path,
                         php_stream_context *context STREAMS_DC) {
    const char *sub = path;
    if (!strncasecmp(sub, "php://", 6)) {
        sub += 6;
    }
    // PHP can keep an input handle after the request ends, even when it opens an empty input at boot.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/ext/standard/php_fopen_wrapper.c#L245-L263
    if (!strcasecmp(sub, "input") &&
        (SG(server_context) || rapira_current_mode() == RAPIRA_MODE_WORKER)) {
        if ((options & STREAM_OPEN_FOR_INCLUDE) && !PG(allow_url_include)) {
            if (options & REPORT_ERRORS) {
                php_error_docref(
                    NULL, E_WARNING,
                    "URL file-access is disabled in the server configuration");
            }
            return NULL;
        }
        if (SG(server_context) && !SG(request_info).request_body) {
            uint8_t view =
                (!SG(request_info).content_type ||
                 (strcmp(SG(request_info).request_method, "POST") != 0 &&
                  !rapira_has_post_entry(SG(request_info).content_type)))
                    ? RAPIRA_BODY_RAW
                    : RAPIRA_BODY_INPUT;
            rapira_install_body(view);
        }
        return rapira_open_body(&rapira_input_stream_ops, RAPIRA_BODY_INPUT);
    }
    return rapira_orig_php_wrapper->wops->stream_opener(
        wrapper, path, mode, options, opened_path, context STREAMS_REL_CC);
}

static const php_stream_wrapper_ops rapira_php_wops = {
    rapira_php_stream_opener,
    NULL, // close
    NULL, // fstat
    NULL, // stat
    NULL, // opendir
    "PHP",
    NULL, // unlink
    NULL, // rename
    NULL, // mkdir
    NULL, // rmdir
    NULL,
};

static const php_stream_wrapper rapira_php_wrapper = {
    &rapira_php_wops,
    NULL,
    0, // is_url
};

static void rapira_post_reader(void) {
    zend_long post_max_size =
        REQUEST_PARSE_BODY_OPTION_GET(post_max_size, SG(post_max_size));
    if (post_max_size > 0 && SG(request_info).content_length > post_max_size) {
        php_error_docref(NULL, E_WARNING,
                         "POST Content-Length of " ZEND_LONG_FMT
                         " bytes exceeds the limit of " ZEND_LONG_FMT " bytes",
                         SG(request_info).content_length, post_max_size);
        if (!SG(request_info).request_body) {
            return;
        }
    } else {
        rapira_rs_buffer_form();
    }
    rapira_release_body();
    rapira_install_body(RAPIRA_BODY_FORM);
}

static void rapira_default_post_reader(void) {
    if (!strcmp(SG(request_info).request_method, "POST") &&
        !SG(request_info).post_entry) {
        rapira_post_reader();
    }
}

// Tracks whether the current cycle or classic request entered the entrypoint directory.
ZEND_TLS bool rapira_cwd_entered = false;

static int rapira_activate(void) {
    if (!rapira_cwd_entered &&
        (SG(request_info).argc > 0 || SG(server_context) != NULL)) {
        const char *dir = rapira_rs_entrypoint_dir();
        if (dir != NULL && *dir != '\0' && rapira_chdir(dir) != SUCCESS) {
            return FAILURE;
        }
        rapira_cwd_entered = true;
    }
    // The host received the whole body. Skip the drain in sapi_deactivate. The multipart handler calls read_post directly.
    // https://github.com/php/php-src/blob/97c4431b40f02d7822d61ee66727702e2da7b028/main/rfc1867.c#L233-L249
    SG(post_read) = true;
    php_handle_auth_data(rapira_rs_authorization());
    return SUCCESS;
}

void rapira_install_request_hooks(void) {
    rapira_orig_error_cb = zend_error_cb;
    zend_error_cb = rapira_error_cb;
    worker_modules[0] =
        zend_hash_str_find_ptr(&module_registry, ZEND_STRL("filter"));
    worker_modules[1] =
        zend_hash_str_find_ptr(&module_registry, ZEND_STRL("imap"));
    // https://github.com/php/php-src/blob/php-8.6.0/main/php_content_types.c#L39-L46
    sapi_register_default_post_reader(rapira_default_post_reader);
    sapi_module.activate = rapira_activate;
    php_stream_wrapper *orig = zend_hash_str_find_ptr(
        php_stream_get_url_stream_wrappers_hash_global(), "php", 3);
    if (orig != NULL && orig->wops != NULL &&
        orig->wops->stream_opener != NULL) {
        rapira_orig_php_wrapper = orig;
        php_unregister_url_stream_wrapper("php");
        php_register_url_stream_wrapper("php", &rapira_php_wrapper);
    }
}

// Boot-registered shutdown functions run once, at cycle end.
ZEND_TLS HashTable *rapira_boot_shutdown_functions = NULL;

void rapira_thread_start(int mode, const rapira_plugin *plugin,
                         const char *name, size_t name_len) {
    (void)ts_resource_ex(0, NULL);
    rapira_tsrmls_cache_update();
    rapira_init_call_stack();
    rapira_unit_timeout = -1;
    rapira_clear_timer_tls();
    rapira_in_handler = false;
    rapira_boot_shutdown_functions = NULL;
    rapira_cwd_entered = false;
    SG(options) |= SAPI_OPTION_NO_CHDIR;
    rapira_set_dispatcher(mode, plugin, name, name_len);
    // Each thread has its own content type table. Keep the POST handler that mbstring selected.
    // https://github.com/php/php-src/blob/php-8.6.0/main/SAPI.c#L50-L55
    sapi_post_entry *entry = zend_hash_str_find_ptr(
        &SG(known_post_content_types), DEFAULT_POST_CONTENT_TYPE,
        sizeof(DEFAULT_POST_CONTENT_TYPE) - 1);
    if (entry) {
        entry->post_reader = rapira_post_reader;
    }
#if PHP_VERSION_ID >= 80500
    rapira_vfs_thread_init();
#endif
}

void rapira_thread_end(void) {
    rapira_safe_unset_timeout();
    // PHP 8.4 to 8.6 destroy only the lists still in TSRM at module shutdown.
    // https://github.com/php/php-src/commit/0a98b97933070124575e12c0bbdfd18371e5def9
    dtor_func_t destructor = EG(persistent_list).pDestructor;
    volatile bool completed = false;
    do {
        zend_try {
            zend_hash_graceful_reverse_destroy(&EG(persistent_list));
            completed = true;
        }
        zend_end_try();
    } while (!completed);
    zend_hash_init(&EG(persistent_list), 8, NULL, destructor, true);
    ts_free_thread();
}

void rapira_stash_boot_shutdown_functions(void) {
    rapira_boot_shutdown_functions = BG(user_shutdown_function_names);
    BG(user_shutdown_function_names) = NULL;
}

static void rapira_restore_boot_shutdown_functions(void) {
    HashTable *boot = rapira_boot_shutdown_functions;
    if (!boot) {
        return;
    }
    rapira_boot_shutdown_functions = NULL;

    HashTable *late = BG(user_shutdown_function_names);
    if (late) {
        zend_string *key = NULL;
        zval *entry = NULL;
        ZEND_HASH_FOREACH_STR_KEY_VAL(late, key, entry) {
            if (key) {
                zend_hash_update(boot, key, entry);
            } else {
                zend_hash_next_index_insert(boot, entry);
            }
        }
        ZEND_HASH_FOREACH_END();
        late->pDestructor = NULL;
        php_free_shutdown_functions();
    }
    BG(user_shutdown_function_names) = boot;
}

int rapira_request_shutdown(void) {
    volatile int bailed = RAPIRA_OK;
    zend_atomic_bool_store_ex(&EG(timed_out), false);
    if (rapira_unit_timeout == 0) {
        rapira_safe_unset_timeout();
        EG(timeout_seconds) = 0;
    } else if (rapira_unit_timeout > 0) {
        rapira_safe_set_timeout(rapira_unit_timeout);
    }
    rapira_unit_timeout = -1;
    rapira_clear_timer_tls();
#ifdef HAVE_PHP_SESSION
    PS(in_save_handler) = false;
#endif
    zend_try {
        rapira_restore_boot_shutdown_functions();
        php_request_shutdown(NULL);
    }
    zend_catch {
        bailed = RAPIRA_BAILOUT;
        zend_try { php_request_shutdown(NULL); }
        zend_end_try();
    }
    zend_end_try();
    rapira_unit_timeout = -1;
    rapira_clear_timer_tls();
    rapira_cwd_entered = false;
    rapira_rs_env_clear();
    rapira_dispatcher_forget();
    for (size_t i = 0; i < rapira_plugin_count; i++) {
        if (rapira_plugins[i].forget != NULL) {
            rapira_plugins[i].forget();
        }
    }
#if PHP_VERSION_ID >= 80500
    ZVAL_UNDEF(&EG(last_fatal_error_backtrace));
#endif
    SG(request_info).content_type_dup = NULL;
    return bailed;
}
