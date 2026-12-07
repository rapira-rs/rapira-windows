<?php

$d = \Rapira\get_dispatcher();
try {
    while (true) {
        $ex = $d->receive();
        parse_str(parse_url($ex->getRequest()->target, PHP_URL_QUERY) ?: '', $q);
        $ex->writeBody('ok');
        if (isset($q['spin'])) {
            while (true) {
                $d->tryReceive();
            }
        }
    }
} catch (\Rapira\Exception\ClosedException) {
}
