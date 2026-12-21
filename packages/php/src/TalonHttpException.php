<?php

declare(strict_types=1);

namespace TalonSearch;

use RuntimeException;

/**
 * Typed HTTP error returned by TalonHttpClient on non-2xx responses.
 */
final class TalonHttpException extends RuntimeException
{
    public function __construct(
        public readonly int $status,
        public readonly string $errorCode,
        public readonly string $responseBody,
        string $message,
    ) {
        parent::__construct($message, $status);
    }
}
