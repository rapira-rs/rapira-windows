<?php

declare(strict_types=1);

$store = \Rapira\Kv\get_client()->getStorage('mock');

while (\Rapira\handle_request(static function () use ($store): bool {
    $uri = $_SERVER['REQUEST_URI'] ?? '/';
    if ($uri === '/renew') {
        usleep(800_000);
        set_time_limit(1);
        echo $store->get('delayed')->await();
        return true;
    }

    if ($uri === '/expire') {
        $store->get('delayed')->await();
        $end = microtime(true) + 0.8;
        while (microtime(true) < $end) {
        }
        echo 'finished';
        return true;
    }

    if ($uri === '/watchdog') {
        $store->get('hang')->await();
        echo 'finished';
        return true;
    }

    if ($uri === '/success') {
        $f = $store->get('delayed');
        try {
            $f->await(10_000);
            echo 'unexpected';
        } catch (\Rapira\Exception\TimeoutException) {
            echo $f->await(), $f->await(0);
        }
        return true;
    }

    if ($uri === '/slow-error') {
        $f = $store->get('slow-err');
        $notComplete = !$f->isComplete();

        $timedOutZero = false;
        try {
            $f->await(0);
        } catch (\Rapira\Exception\TimeoutException) {
            $timedOutZero = true;
        }

        $fiber = new Fiber(static function () use ($f) {
            try {
                $f->await();
            } catch (\Rapira\Kv\Exception\StorageException $e) {
                return $e;
            }
        });
        $fiber->start();
        $firstEx = $fiber->isTerminated() ? $fiber->getReturn() : null;

        $secondEx = null;
        try {
            $f->await();
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            $secondEx = $e;
        }

        echo json_encode([
            'not_complete_initially' => $notComplete,
            'await_zero_timed_out' => $timedOutZero,
            'fiber_completed' => $fiber->isTerminated(),
            'complete_after_await' => $f->isComplete(),
            'backend_failure' => str_contains($firstEx?->getMessage() ?? '', 'simulated backend failure'),
            'same_exception_instance' => ($firstEx !== null && $firstEx === $secondEx),
        ], JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/backend-timeout') {
        $f = $store->get('hang');
        $fiber = new Fiber(static function () use ($f) {
            try {
                $f->await(10000);
            } catch (\Rapira\Exception\TimeoutException) {
                return 'wait-timeout';
            }
        });
        $fiber->start();
        echo $fiber->getReturn() . ',';
        try {
            $f->await();
            echo 'unexpected';
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            echo 'storage-timeout:' . (str_contains($e->getMessage(), 'timed out') ? 'yes' : $e->getMessage());
        }
        return true;
    }

    if ($uri === '/unawaited-error') {
        // Start a failing operation and drop the Future without awaiting it.
        $store->get('unawaited-fail');
        echo 'dropped';
        return true;
    }

    if ($uri === '/unawaited-hang') {
        // Leave an unawaited backend operation pending so server shutdown must drain it.
        $store->get('drain-hang');
        echo 'spawned';
        return true;
    }

    echo 'ok';
    return true;
})) {
}
