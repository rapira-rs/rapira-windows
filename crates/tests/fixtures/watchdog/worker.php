<?php

$handler = static function (): void {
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
    header('Content-Length: 2');
    echo 'ok';
};

while (\Rapira\handle_request($handler)) {
}
