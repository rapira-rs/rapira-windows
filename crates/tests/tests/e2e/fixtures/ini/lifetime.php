<?php

function settings(string $path): string
{
    if ($path === '/change') {
        ini_set('default_mimetype', '');
        ini_set('precision', '5');
    }
    return sprintf("default_mimetype='%s' precision=%s", ini_get('default_mimetype'), ini_get('precision'));
}

if (\Rapira\get_mode() === \Rapira\Mode::Worker) {
    while (\Rapira\handle_request(static function (): void {
        echo settings($_SERVER['REQUEST_URI']);
    })) {
    }
    return;
}

$dispatcher = \Rapira\get_dispatcher();
try {
    while (true) {
        $exchange = $dispatcher->receive();
        $exchange->writeBody(settings($exchange->getRequest()->target));
    }
} catch (\Rapira\Exception\ClosedException) {
}
