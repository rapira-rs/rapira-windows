<?php

$app = bin2hex(random_bytes(8));
$handler = static function () use ($app): void {
    if (isset($_GET['sleep'])) {
        // On Windows, PHP checks interrupt flags between 1-second sleeps.
        for ($elapsed = 0; $elapsed < 10; $elapsed++) {
            sleep(1);
        }
    } elseif (isset($_GET['read'])) {
        $socket = stream_socket_client('tcp://127.0.0.1:' . (int) $_GET['read']);
        stream_set_timeout($socket, 20);
        fread($socket, 1);
        fclose($socket);
    }
    $body = isset($_GET['app']) ? $app : 'ok';
    header('Content-Length: ' . strlen($body));
    echo $body;
};

while (\Rapira\handle_request($handler)) {
}
