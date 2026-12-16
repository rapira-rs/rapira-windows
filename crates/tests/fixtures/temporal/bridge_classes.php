<?php

declare(strict_types=1);

use Temporal\Internal\Bridge\BridgeException;
use Temporal\Internal\Bridge\DeadlockError;
use Temporal\Internal\Bridge\RpcException;
use Temporal\Internal\Bridge\Runtime;

$handler = static function (): void {
    $classes = [BridgeException::class, RpcException::class, DeadlockError::class, Runtime::class];
    echo json_encode([
        'sapi' => PHP_SAPI,
        'classes' => array_values(array_filter($classes, static fn(string $class): bool => class_exists($class, false))),
    ], JSON_THROW_ON_ERROR);
};

if (PHP_SAPI === 'cli') {
    $handler();
    return;
}

while (\Rapira\handle_request($handler)) {
}
