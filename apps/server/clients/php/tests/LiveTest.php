<?php

declare(strict_types=1);

namespace Hashinbox\Tests;

use Hashinbox\HttpClient;
use Hashinbox\Middleware;
use Hashinbox\Secret;
use PHPUnit\Framework\TestCase;

use function Hashinbox\assetsList;
use function Hashinbox\healthGet;

/**
 * Against a running server: `HASHINBOX_URL`, and `HASHINBOX_KEY_ID` with
 * `HASHINBOX_KEY_SECRET` for the calls a key makes.
 */
final class LiveTest extends TestCase
{
    private static function url(): string
    {
        $url = getenv('HASHINBOX_URL');
        if (!is_string($url) || $url === '') {
            self::markTestSkipped('HASHINBOX_URL is not set');
        }
        return $url;
    }

    public function testHealth(): void
    {
        healthGet(new HttpClient(self::url()));
        $this->addToAssertionCount(1);
    }

    public function testAKeySession(): void
    {
        $url = self::url();
        [$id, $value] = [getenv('HASHINBOX_KEY_ID'), getenv('HASHINBOX_KEY_SECRET')];
        if (!is_string($id) || !is_string($value)) {
            self::markTestSkipped('HASHINBOX_KEY_ID and HASHINBOX_KEY_SECRET are not set');
        }
        $session = Secret::parse($id, $value)->issue();
        assetsList((new HttpClient($url))->use(Middleware::token($session->token)));
        $this->addToAssertionCount(1);
    }
}
