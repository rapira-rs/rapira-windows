<?php

declare(strict_types=1);

function storageFailure(\Rapira\Future $future, int $wait = -1): string
{
    try {
        $future->await($wait);
    } catch (\Rapira\Kv\Exception\StorageException $e) {
        return $e->getMessage();
    }
    throw new \RuntimeException('Expected a storage failure');
}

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

    if ($uri === '/timeout-longer') {
        $res['base_msg'] = storageFailure($store->get('slow-1'));
        $long = $store->withTimeout(1_000_000);
        $res['long_val'] = $long->get('slow-2')->await();
        $res['base_after_long'] = storageFailure($store->get('slow-3'));
        $res['reset_msg'] = storageFailure($long->withTimeout(null)->get('slow-4'));
        $res['max_val'] = $store->withTimeout(PHP_INT_MAX)->get('slow-5')->await();

        $f = $long->get('slow-6');
        try {
            $f->await(20_000);
            $res['await_short_timed_out'] = false;
        } catch (\Rapira\Exception\TimeoutException) {
            $res['await_short_timed_out'] = true;
        }
        $res['await_after_short'] = $f->await();

        $chainedShort = $long->withTimeout(60_000);
        $res['chained_differs'] = ($chainedShort !== $long);
        $res['chained_short_msg'] = storageFailure($chainedShort->get('slow-7'));
        $res['long_after_chained'] = $long->get('slow-8')->await();

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    if ($uri === '/timeout-shorter') {
        $res = [];
        $fast = $store->withTimeout(60_000);
        $sync = $store->withTimeout(2_000_000);
        // A late reply must stay with its original command.
        $drain = static function () use ($sync): void {
            if ($sync->get('sync')->await() !== 'sync') {
                throw new \RuntimeException('Unexpected response after a timeout');
            }
        };

        $t0 = hrtime(true);
        $res['read_msg'] = storageFailure($fast->get('slow-get'));
        $res['read_ms'] = (hrtime(true) - $t0) / 1_000_000;
        $drain();

        $verbs = [
            'get_many' => static fn() => $fast->getMany(['slow-mget']),
            'has' => static fn() => $fast->has('slow-has'),
            'set' => static fn() => $fast->set('slow-set', 'v', 500_000),
            'set_no_ttl' => static fn() => $fast->set('slow-set-no-ttl', 'v'),
            'set_many' => static fn() => $fast->setMany(['slow-mset' => 'v'], 500_000),
            'set_many_no_ttl' => static fn() => $fast->setMany(['slow-mset-no-ttl' => 'v']),
            'delete' => static fn() => $fast->delete('slow-del'),
            'delete_many' => static fn() => $fast->deleteMany(['slow-mdel']),
            'set_ttl' => static fn() => $fast->setTtl('slow-ttl', 500_000),
            'set_ttl_null' => static fn() => $fast->setTtl('slow-persist', null),
            'clear' => static fn() => $fast->clear(),
        ];
        foreach ($verbs as $name => $call) {
            $res['verbs'][$name] = storageFailure($call());
            $drain();
        }

        $res['sub_ms_msg'] = storageFailure($store->withTimeout(500)->get('slow-sub'));
        $drain();

        $f = $store->withTimeout(60_000)->get('slow-call');
        usleep(250_000);
        $res['call_time_complete'] = $f->isComplete();
        $res['call_time_await_zero'] = storageFailure($f, 0);

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    if (str_starts_with($uri, '/kv-get')) {
        $key = $_GET['key'] ?? 'k';
        $target = isset($_GET['timeout']) ? $store->withTimeout((int) $_GET['timeout']) : $store;
        try {
            echo 'ok:' . ($target->get($key)->await() ?? 'null');
        } catch (\Rapira\Kv\Exception\StorageException $e) {
            echo 'err:' . $e->getMessage();
        }
        return true;
    }

    if ($uri === '/timeout-reconnect') {
        $res = [];
        $res['disconnect_msg'] = storageFailure($store->get('drop-and-stall'));
        $t0 = hrtime(true);
        $res['reconnect_msg'] = storageFailure($store->withTimeout(80_000)->get('after-drop'));
        $res['reconnect_ms'] = (hrtime(true) - $t0) / 1_000_000;

        echo json_encode($res, JSON_THROW_ON_ERROR);
        return true;
    }

    echo 'ok';
    return true;
})) {
}
