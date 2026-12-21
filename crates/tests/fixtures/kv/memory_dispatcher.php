<?php

declare(strict_types=1);

$d = \Rapira\get_dispatcher();
$worker = bin2hex(random_bytes(8));
$client = \Rapira\Kv\get_client();
$sameClient = \Rapira\Kv\get_client();
$zeta = $client->getStorage('zeta');
$alpha = $client->getStorage('alpha');

while (true) {
    try {
        $ex = $d->receive();
    } catch (\Rapira\Exception\ClosedException) {
        break;
    }

    $target = $ex->getRequest()->target;

    if ($target === '/contract') {
        $checks = [];
        $checks['same_client'] = ($client === $sameClient);
        $checks['same_storage'] = ($zeta === $client->getStorage('zeta'));
        $checks['names'] = $client->getStorageNames();
        $checks['zeta_name'] = $zeta->name();
        $checks['alpha_name'] = $alpha->name();

        try {
            $client->getStorage('missing');
            $checks['no_storage'] = 'none';
        } catch (\Rapira\Kv\Exception\NoStorageError $e) {
            $checks['no_storage'] = ($e instanceof \Error && $e instanceof \Rapira\Exception\RapiraThrowable) ? 'ok' : 'bad-hierarchy';
        }

        $checks['absent_get'] = $zeta->get('missing')->await();
        $checks['absent_has'] = $zeta->has('missing')->await();
        $fSet = $zeta->set('empty', '');
        $checks['inline_complete'] = $fSet->isComplete();
        $checks['set_ret'] = $fSet->await();
        $checks['set_repeat'] = $fSet->await();
        $checks['empty_get'] = $zeta->get('empty')->await();
        $checks['empty_has'] = $zeta->has('empty')->await();

        $binKey = "bin\0key";
        $binVal = "a\0b\xff";
        $zeta->set($binKey, $binVal)->await();
        $checks['bin_roundtrip'] = ($zeta->get($binKey)->await() === $binVal);

        $zeta->setMany(['-' => 'dash', '42' => 'answer', PHP_INT_MIN => 'min', 'first' => '1', 'second' => '2'])->await();
        $gotMany = $zeta->getMany(['-', 'second', 'absent', '42', (string) PHP_INT_MIN, 'first'])->await();
        $checks['many_keys'] = array_keys($gotMany);
        $checks['many_vals'] = array_values($gotMany);
        $checks['empty_get_many'] = $zeta->getMany([])->await();
        $checks['empty_set_many'] = $zeta->setMany([])->await();
        $checks['empty_del_many'] = $zeta->deleteMany([])->await();

        $zeta->delete('first')->await();
        $zeta->delete('never-existed')->await();
        $zeta->deleteMany(['second', 'nope'])->await();
        $checks['after_del'] = [
            $zeta->has('first')->await(),
            $zeta->has('second')->await(),
            $zeta->has('42')->await(),
        ];

        $checks['set_ttl_missing'] = $zeta->setTtl('no-such-key', 500_000)->await();
        $zeta->set('temp_get', 'v', 1_000_000)->await();
        $checks['set_ttl_clear'] = $zeta->setTtl('temp_get', null)->await();
        $checks['set_ttl_short'] = $zeta->setTtl('temp_get', 20_000)->await();
        $zeta->set('temp_has', 'v', 20_000)->await();
        $zeta->set('temp_ttl', 'v', 20_000)->await();
        usleep(35_000);
        $checks['expired_get'] = $zeta->get('temp_get')->await();
        $checks['expired_has'] = $zeta->has('temp_has')->await();
        $checks['expired_set_ttl'] = $zeta->setTtl('temp_ttl', 500_000)->await();
        $checks['expired_set_ttl_absent'] = $zeta->get('temp_ttl')->await();

        $alpha->set('keep', 'alive')->await();
        $zeta->set('drop_me', 'now')->await();
        $zeta->clear()->await();
        $checks['after_clear_zeta'] = $zeta->get('drop_me')->await();
        $checks['after_clear_alpha'] = $alpha->get('keep')->await();

        foreach (['interface' => \Rapira\Kv\KvStorage::class, 'implementation' => $zeta] as $source => $storage) {
            $method = new \ReflectionMethod($storage, 'withTimeout');
            $param = $method->getParameters()[0];
            $checks['signature'][$source] = [
                'count' => $method->getNumberOfParameters(),
                'name' => $param->getName(),
                'type' => (string) $param->getType(),
                'optional' => $param->isOptional(),
                'return' => (string) $method->getReturnType(),
            ];
        }

        $timed = $alpha->withTimeout(50_000);
        $chained = $timed->withTimeout(10_000);
        $minTimeout = $alpha->withTimeout(1);
        $reset = $timed->withTimeout(null);
        $maxTimeout = $alpha->withTimeout(PHP_INT_MAX);
        $checks['wt_immutability'] = [
            'timed_differs' => ($timed !== $alpha),
            'base_unchanged' => ($alpha === $client->getStorage('alpha')),
            'timed_name' => $timed->name(),
            'chained_name' => $chained->name(),
            'min_name' => $minTimeout->name(),
            'reset_differs_timed' => ($reset !== $timed),
            'reset_differs_base' => ($reset !== $alpha),
            'reset_name' => $reset->name(),
            'max_differs' => ($maxTimeout !== $alpha),
        ];
        $timed->set('only_alpha', 'yes')->await();
        $timed->setMany(['m1' => 'v1', 'm2' => 'v2'], 500_000)->await();
        $checks['wt_crud'] = [
            'timed_get' => $timed->get('only_alpha')->await(),
            'alpha_get' => $alpha->get('only_alpha')->await(),
            'reset_get' => $reset->get('only_alpha')->await(),
            'max_get' => $maxTimeout->get('only_alpha')->await(),
            'zeta_isolated' => $zeta->get('only_alpha')->await(),
            'timed_has' => $timed->has('m1')->await(),
            'timed_get_many' => $timed->getMany(['m1', 'm2'])->await(),
            'timed_set_ttl' => $timed->setTtl('m1', 500_000)->await(),
        ];
        $timed->delete('only_alpha')->await();
        $timed->deleteMany(['m1', 'm2'])->await();
        $checks['wt_after_del'] = [
            'alpha_has_deleted' => $alpha->has('only_alpha')->await(),
            'alpha_get_many_deleted' => $alpha->getMany(['m1', 'm2'])->await(),
        ];
        $timed->set('clear_me', 'gone')->await();
        $zeta->set('keep', 'alive')->await();
        $chained->clear()->await();
        $checks['wt_after_clear'] = [
            'alpha_cleared' => $alpha->get('clear_me')->await(),
            'zeta_preserved' => $zeta->get('keep')->await(),
        ];
        $zeta->delete('keep')->await();

        $valErrors = [];
        foreach ([
            'empty_get' => static fn() => $zeta->get(''),
            'empty_set' => static fn() => $zeta->set('', 'v'),
            'zero_ttl' => static fn() => $zeta->set('k', 'v', 0),
            'wt_zero' => static fn() => $zeta->withTimeout(0),
            'wt_neg' => static fn() => $zeta->withTimeout(-1),
            'wt_int_min' => static fn() => $zeta->withTimeout(PHP_INT_MIN),
            'neg_ttl' => static fn() => $zeta->set('k', 'v', -10),
            'bad_set_ttl' => static fn() => $zeta->setTtl('k', 0),
            'bad_set_many_ttl' => static fn() => $zeta->setMany(['k' => 'v'], 0),
            'empty_get_many_item' => static fn() => $zeta->getMany(['ok', '']),
            'empty_set_many_key' => static fn() => $zeta->setMany(['' => 'v']),
            'bad_await_timeout' => static fn() => $fSet->await(-2),
            'oversized_value' => static fn() => $zeta->set('big', str_repeat('a', 2 * 1024 * 1024)),
        ] as $label => $fn) {
            try {
                $fn();
                $valErrors[$label] = 'none';
            } catch (\ValueError) {
                $valErrors[$label] = 'ValueError';
            }
        }
        $checks['value_errors'] = $valErrors;

        $typeErrors = [];
        foreach ([
            'get_many_int' => static fn() => $zeta->getMany([123]),
            'set_many_int_val' => static fn() => $zeta->setMany(['k' => 123]),
            'wt_string' => static fn() => $zeta->withTimeout('100'),
            'del_many_null' => static fn() => $zeta->deleteMany([null]),
        ] as $label => $fn) {
            try {
                $fn();
                $typeErrors[$label] = 'none';
            } catch (\TypeError) {
                $typeErrors[$label] = 'TypeError';
            }
        }
        $checks['type_errors'] = $typeErrors;

        try {
            $zeta->withTimeout();
            $checks['wt_missing_arg'] = 'none';
        } catch (\ArgumentCountError) {
            $checks['wt_missing_arg'] = 'ArgumentCountError';
        }

        $cloneBlocked = 0;
        foreach ([$client, $zeta, $timed, $fSet] as $obj) {
            try {
                clone $obj;
            } catch (\Error) {
                $cloneBlocked++;
            }
        }
        $checks['clone_blocked'] = $cloneBlocked;

        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode($checks, JSON_THROW_ON_ERROR), true);
        continue;
    }

    if ($target === '/write-hold') {
        $alpha->set('shared', 'from:' . $worker)->await();
        \Rapira\log('kv-write-ready');
        $deadline = microtime(true) + 10;
        while (!is_file(__DIR__ . '/release') && microtime(true) < $deadline) {
            usleep(10_000);
        }
        $ex->writeHead(200);
        $ex->writeBody($worker, true);
        continue;
    }

    if ($target === '/read') {
        $val = $alpha->get('shared')->await() ?? 'missing';
        $ex->writeHead(200, ['content-type' => ['application/json']]);
        $ex->writeBody(json_encode(['worker' => $worker, 'val' => $val], JSON_THROW_ON_ERROR), true);
        continue;
    }

    $ex->writeHead(404);
    $ex->writeBody('not found', true);
}
