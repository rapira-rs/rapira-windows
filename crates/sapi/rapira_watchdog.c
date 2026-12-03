#include "rapira_sapi.h"

#include <Zend/zend_atomic.h>

static SRWLOCK rapira_watchdog_lock = SRWLOCK_INIT;
static zend_executor_globals **rapira_watchdog_slots = NULL;
static size_t rapira_watchdog_cap = 0;

void rapira_watchdog_register(size_t slot) {
    zend_executor_globals *eg = rapira_eg();
    AcquireSRWLockExclusive(&rapira_watchdog_lock);
    if (slot >= rapira_watchdog_cap) {
        size_t next = rapira_watchdog_cap ? rapira_watchdog_cap : 16;
        while (next <= slot) {
            next *= 2;
        }
        zend_executor_globals **grown = realloc(
            rapira_watchdog_slots, next * sizeof(*rapira_watchdog_slots));
        if (grown != NULL) {
            memset(grown + rapira_watchdog_cap, 0,
                   (next - rapira_watchdog_cap) *
                       sizeof(*rapira_watchdog_slots));
            rapira_watchdog_slots = grown;
            rapira_watchdog_cap = next;
        }
    }
    if (slot < rapira_watchdog_cap) {
        rapira_watchdog_slots[slot] = eg;
    }
    ReleaseSRWLockExclusive(&rapira_watchdog_lock);
}

void rapira_watchdog_unregister(size_t slot) {
    AcquireSRWLockExclusive(&rapira_watchdog_lock);
    if (slot < rapira_watchdog_cap) {
        rapira_watchdog_slots[slot] = NULL;
    }
    ReleaseSRWLockExclusive(&rapira_watchdog_lock);
}

void rapira_watchdog_interrupt(size_t slot) {
    AcquireSRWLockShared(&rapira_watchdog_lock);
    if (slot < rapira_watchdog_cap) {
        zend_executor_globals *eg = rapira_watchdog_slots[slot];
        if (eg != NULL) {
            zend_atomic_bool_store_ex(&eg->timed_out, true);
            zend_atomic_bool_store_ex(&eg->vm_interrupt, true);
        }
    }
    ReleaseSRWLockShared(&rapira_watchdog_lock);
}

void rapira_watchdog_clear(size_t slot) {
    AcquireSRWLockShared(&rapira_watchdog_lock);
    if (slot < rapira_watchdog_cap) {
        zend_executor_globals *eg = rapira_watchdog_slots[slot];
        if (eg != NULL) {
            // The VM also uses vm_interrupt for pending extension callbacks.
            // https://github.com/php/php-src/blob/php-8.6.0/Zend/zend_vm_def.h#L10737-L10753
            zend_atomic_bool_store_ex(&eg->timed_out, false);
        }
    }
    ReleaseSRWLockShared(&rapira_watchdog_lock);
}

void rapira_watchdog_shutdown(void) {
    AcquireSRWLockExclusive(&rapira_watchdog_lock);
    free(rapira_watchdog_slots);
    rapira_watchdog_slots = NULL;
    rapira_watchdog_cap = 0;
    ReleaseSRWLockExclusive(&rapira_watchdog_lock);
}
