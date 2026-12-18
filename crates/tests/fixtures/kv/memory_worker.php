<?php

declare(strict_types=1);

$worker = bin2hex(random_bytes(8));
$client = \Rapira\Kv\get_client();
$store = $client->getStorage('cache');

while (\Rapira\handle_request(static function () use ($worker, $client, $store): bool {
    if (\Rapira\Kv\get_client() !== $client || $client->getStorage('cache') !== $store) {
        http_response_code(500);
        echo 'changed KV handle';
        return true;
    }
    if ($_SERVER['REQUEST_URI'] === '/write-hold') {
        $store->set('shared', 'from:' . $worker)->await();
        \Rapira\log('kv-write-ready');
        $deadline = microtime(true) + 10;
        while (!is_file(__DIR__ . '/release') && microtime(true) < $deadline) {
            usleep(10_000);
        }
        echo $worker;
    } else {
        $val = $store->get('shared')->await();
        echo json_encode(['worker' => $worker, 'val' => $val], JSON_THROW_ON_ERROR);
    }
    return true;
})) {
}
