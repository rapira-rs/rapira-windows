<?php

declare(strict_types=1);

echo json_encode([
    'fn' => function_exists('Rapira\\Kv\\get_client'),
    'client' => interface_exists(\Rapira\Kv\KvClient::class),
    'storage' => interface_exists(\Rapira\Kv\KvStorage::class),
    'err' => class_exists(\Rapira\Kv\Exception\StorageException::class),
], JSON_THROW_ON_ERROR);
