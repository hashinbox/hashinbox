<?php

declare(strict_types=1);

namespace Hashinbox\Tests;

use Hashinbox\ApiError;
use Hashinbox\CreateSessionRequest;
use Hashinbox\CreateWalletRequest;
use Hashinbox\Header;
use Hashinbox\HttpClient;
use Hashinbox\Json;
use Hashinbox\KeyRevokeRequest;
use Hashinbox\Kind;
use Hashinbox\LogsStreamRequest;
use Hashinbox\Middleware;
use Hashinbox\Reason;
use Hashinbox\Reply;
use Hashinbox\Session;
use Hashinbox\SessionCreateRequest;
use Hashinbox\SessionDeleteRequest;
use Hashinbox\SessionStore;
use Hashinbox\TwoFactorStopRequest;
use Hashinbox\VersionGetRequest;
use Hashinbox\WalletGetRequest;
use Hashinbox\WalletsCreateRequest;
use Hashinbox\WalletsListRequest;
use PHPUnit\Framework\TestCase;
use RuntimeException;

use function Hashinbox\keyRevoke;
use function Hashinbox\logsStream;
use function Hashinbox\sessionCreate;
use function Hashinbox\sessionDelete;
use function Hashinbox\twoFactorStop;
use function Hashinbox\walletGet;
use function Hashinbox\walletsCreate;

/**
 * `HttpClient` and its middleware against a fake transport: URLs, bearer,
 * errors, 401 rules, login, two-factor, SSE.
 *
 * @phpstan-type Answer array{int, string|list<string>}|array{int, string|list<string>, array<string, string>}|RuntimeException
 */
final class ClientTest extends TestCase
{
    /** The user a login answers. */
    private const ISSUED_TO = [
        'id' => 'u', 'email' => 'u@example.com', 'name' => 'U', 'login' => true,
        'recovery' => false, 'scopes' => [], 'created_at' => 0,
    ];

    private const WALLET = '{"id": "ethereum.mainnet.0xabc", "chain": "ethereum", "network": "mainnet", "address": "0xabc",'
        . ' "external_id": null, "indexes": {}, "keyed": true, "tags": []}';

    private static function user(): Session
    {
        return Session::parse(Json::string(Json::object(Golden::load('session.json')['user'])['token']));
    }

    /**
     * @param array<string, mixed> $error
     * @return array{int, string}
     */
    private static function error(int $status, array $error): array
    {
        return [$status, Json::dump($error)];
    }

    /**
     * @return array{int, string}
     */
    private static function unauthenticated(string $reason): array
    {
        return self::error(401, ['kind' => 'unauthenticated', 'message' => $reason, 'reason' => $reason]);
    }

    /**
     * A transport answering each request with the next of `$answers` (an
     * exception thrown); a 500 once they run out.
     *
     * @param Answer ...$answers
     */
    private static function fake(array|RuntimeException ...$answers): FakeTransport
    {
        return new FakeTransport(static function (array $request) use (&$answers): array {
            $answer = array_shift($answers) ?? [500, ''];
            if ($answer instanceof RuntimeException) {
                throw $answer;
            }
            return $answer;
        });
    }

    /**
     * A client sending `$store`'s session, two-factor and renewal as middleware.
     */
    private static function sessions(FakeTransport $fake, SessionStore $store): HttpClient
    {
        return (new HttpClient('', transport: $fake))
            ->use(Middleware::totp($store))
            ->use(Middleware::session($store))
            ->use(Middleware::renew($store));
    }

    /**
     * What `$fake` was sent, `[Authorization, X-Totp]` per request.
     *
     * @return list<array{?string, ?string}>
     */
    private static function auth(FakeTransport $fake): array
    {
        return array_map(
            static fn(array $sent): array => [$sent['headers']['Authorization'] ?? null, $sent['headers'][Header::Totp] ?? null],
            $fake->sent,
        );
    }

    public function testPathQueryBodyAndBearer(): void
    {
        $fake = self::fake([201, self::WALLET], [200, '{"items": [], "next_cursor": null}'], [204, '']);
        $user = self::user();
        $api = (new HttpClient('http://hashinbox.test/', transport: $fake))->use(Middleware::token($user->token));
        walletsCreate($api, new WalletsCreateRequest(new CreateWalletRequest(chain: 'ethereum', network: 'mainnet')));
        $api->send(new WalletsListRequest(limit: 5));
        keyRevoke($api, new KeyRevokeRequest('hip/a b'));
        [$post, $get, $delete] = $fake->sent;
        self::assertSame('http://hashinbox.test/api/org/wallets', $post['url']);
        self::assertSame('{"chain":"ethereum","network":"mainnet"}', $post['body']);
        self::assertSame('application/json', $post['headers']['Content-Type']);
        self::assertSame("Bearer {$user->token}", $post['headers']['Authorization']);
        self::assertSame('http://hashinbox.test/api/org/wallets?limit=5', $get['url']);
        self::assertNull($get['body']);
        self::assertSame(['DELETE', 'http://hashinbox.test/api/org/keys/hip%2Fa%20b'], [$delete['method'], $delete['url']]);
    }

    public function testAnErrorIsAnApiErrorAndAny401ForTheSessionDropsIt(): void
    {
        $fake = self::fake(
            self::error(404, ['kind' => 'not_found', 'message' => 'no such wallet', 'details' => ['metadata' => ['id' => 'a.b.c']]]),
            self::unauthenticated('wrong_credentials'),
            self::unauthenticated('session_expired'),
        );
        $user = self::user();
        $changes = [];
        $store = new SessionStore($user, onSession: static function (?Session $session) use (&$changes): void {
            $changes[] = $session;
        });
        $api = self::sessions($fake, $store);
        try {
            walletGet($api, new WalletGetRequest('a.b.c'));
            self::fail('no error');
        } catch (ApiError $error) {
            self::assertSame([404, Kind::NotFound, 'no such wallet', ['id' => 'a.b.c']], [$error->status, $error->kind, $error->getMessage(), $error->details->metadata]);
        }
        self::assertSame($user, $store->session());
        foreach (['wrong_credentials', 'session_expired'] as $reason) {
            try {
                walletGet($api, new WalletGetRequest('a.b.c'));
                self::fail('no error');
            } catch (ApiError $error) {
                self::assertSame($reason, $error->reason);
            }
            self::assertNull($store->session());
        }
        self::assertNull(self::auth($fake)[2][0], 'dropped: none sent');
        self::assertSame([null], $changes);
    }

    public function testALoginSendsNoBearerAndItsFailureKeepsTheSession(): void
    {
        $user = Json::object(Golden::load('session.json')['user']);
        $fake = self::fake(
            self::unauthenticated('totp_required'),
            [201, Json::dump(['token' => $user['token'], 'expires_at' => $user['exp'], 'user' => self::ISSUED_TO])],
            [204, ''],
        );
        $kept = self::user();
        $store = new SessionStore($kept);
        $api = self::sessions($fake, $store);
        $login = new SessionCreateRequest(new CreateSessionRequest(email: 'a@b.c', password: 'pw'));
        try {
            sessionCreate($api, $login);
            self::fail('logged in');
        } catch (ApiError $error) {
            self::assertSame(Reason::TotpRequired, $error->reason);
        }
        self::assertSame($kept, $store->session());
        $store->setSession(Session::parse(sessionCreate($api, $login)->token));
        sessionDelete($api, new SessionDeleteRequest(all: true));
        self::assertSame([[null, null], [null, null], ['Bearer ' . Json::string($user['token']), null]], self::auth($fake));
        self::assertSame('{"email":"a@b.c","password":"pw"}', $fake->sent[1]['body']);
        self::assertSame('/api/session?all=true', $fake->sent[2]['url']);
    }

    public function testAnAnswersXSessionBecomesTheStoresSession(): void
    {
        $renewed = Json::list(Golden::load('session.json')['sessions'], static fn(mixed $case): string => Json::string(Json::object($case)['token']))[0];
        $fake = self::fake([200, self::WALLET, ['x-session' => $renewed]], [200, self::WALLET]);
        $changes = [];
        $store = new SessionStore(self::user(), onSession: static function (?Session $session) use (&$changes): void {
            $changes[] = $session?->token;
        });
        $api = self::sessions($fake, $store);
        walletGet($api, new WalletGetRequest('a.b.c'));
        self::assertSame($renewed, $store->session()?->token);
        self::assertSame([$renewed], $changes);
        walletGet($api, new WalletGetRequest('a.b.c'));
        self::assertSame("Bearer {$renewed}", self::auth($fake)[1][0]);
    }

    public function testTotpRequiredAsksAndRetriesWithTheCodeAWrongCodeAsksAgain(): void
    {
        $fake = self::fake(self::unauthenticated('totp_required'), self::unauthenticated('wrong_credentials'), [204, '']);
        $asked = [];
        $codes = ['111111', '222222'];
        $user = self::user();
        $store = new SessionStore($user, totp: static function ($sent, ApiError $error) use (&$asked, &$codes): ?string {
            $asked[] = $error->reason;
            return array_shift($codes);
        });
        twoFactorStop(self::sessions($fake, $store));
        self::assertSame(['totp_required', 'wrong_credentials'], $asked);
        $bearer = "Bearer {$user->token}";
        self::assertSame([[$bearer, null], [$bearer, '111111'], [$bearer, '222222']], self::auth($fake));
        self::assertSame($user, $store->session());
    }

    public function testACancelledCodeThrowsThe401AndKeepsTheSession(): void
    {
        $fake = self::fake(self::unauthenticated('totp_required'), self::unauthenticated('wrong_credentials'));
        $codes = ['111111', null];
        $user = self::user();
        $store = new SessionStore($user, totp: static function () use (&$codes): ?string {
            return array_shift($codes);
        });
        try {
            self::sessions($fake, $store)->send(new TwoFactorStopRequest());
            self::fail('no error');
        } catch (ApiError $error) {
            self::assertSame([401, Reason::WrongCredentials], [$error->status, $error->reason]);
        }
        self::assertCount(2, $fake->sent);
        self::assertSame($user, $store->session());
    }

    public function testALoginsTotpRequiredAsksTooItsWrongPasswordJustThrows(): void
    {
        $user = Json::object(Golden::load('session.json')['user']);
        $fake = self::fake(
            self::unauthenticated('totp_required'),
            [201, Json::dump(['token' => $user['token'], 'expires_at' => $user['exp'], 'user' => self::ISSUED_TO])],
            self::unauthenticated('wrong_credentials'),
        );
        $asked = 0;
        $store = new SessionStore(totp: static function () use (&$asked): string {
            $asked++;
            return '123456';
        });
        $api = self::sessions($fake, $store);
        $login = new SessionCreateRequest(new CreateSessionRequest(email: 'a@b.c', password: 'pw'));
        self::assertSame($user['token'], sessionCreate($api, $login)->token);
        self::assertSame([[null, null], [null, '123456']], self::auth($fake));
        self::assertSame('{"email":"a@b.c","password":"pw"}', $fake->sent[1]['body']);
        try {
            sessionCreate($api, $login);
            self::fail('logged in');
        } catch (ApiError $error) {
            self::assertSame(Reason::WrongCredentials, $error->reason);
        }
        self::assertSame(1, $asked);
    }

    public function testACallReturnsOnlyAfterEveryHookOfEveryAttempt(): void
    {
        $fake = self::fake([200, '{"n": 1}'], [200, '{"n": 2}']);
        $done = [];
        $api = (new HttpClient('', transport: $fake))
            ->use(new Middleware(after: static function ($sent, Reply $reply, \Closure $retry): ?Reply {
                if (!isset($sent->headers['X-Again'])) {
                    $sent->headers['X-Again'] = '1';
                    $retry($sent);
                }
                return null;
            }))
            ->use(new Middleware(after: static function ($sent, Reply $reply) use (&$done): ?Reply {
                $done[] = Json::object(Json::decode($reply->body()))['n'];
                return null;
            }));
        self::assertSame(['n' => 1], $api->send(new VersionGetRequest()));
        self::assertCount(2, $fake->sent);
        self::assertSame([2, 1], $done, 'a retry runs to its end inside the hook that asked it');
    }

    public function testATimeoutAndANetworkFailureAreTheirKinds(): void
    {
        $fake = self::fake(new RuntimeException('curl: timed out', CURLE_OPERATION_TIMEDOUT), new RuntimeException('curl: refused', CURLE_COULDNT_CONNECT));
        $api = new HttpClient('', transport: $fake);
        foreach ([Kind::DeadlineExceeded, Kind::Unavailable] as $kind) {
            try {
                $api->send(new VersionGetRequest());
                self::fail('no error');
            } catch (ApiError $error) {
                self::assertSame([0, $kind], [$error->status, $error->kind]);
                self::assertInstanceOf(RuntimeException::class, $error->getPrevious());
            }
        }
    }

    public function testAStreamYieldsItsEvents(): void
    {
        $chunks = [": keep-alive\n\n", "data: {\"id\": 0}\n", "\nevent: missed\r\n", "data: {\"missed\": 2}\r\n\r\n"];
        $fake = new FakeTransport(static function (array $request) use ($chunks): array {
            self::assertSame('text/event-stream', $request['headers']['Accept']);
            self::assertTrue($request['stream']);
            return [200, $chunks];
        });
        $api = (new HttpClient('http://hashinbox.test', transport: $fake))->use(Middleware::token(self::user()->token));
        $raw = iterator_to_array(logsStream($api), false);
        self::assertSame(['message', 'missed'], array_map(static fn($event): string => $event->event, $raw));
        $typed = iterator_to_array($api->stream(new LogsStreamRequest()), false);
        self::assertSame([['id' => 0], ['missed' => 2]], array_map(static fn($event): mixed => $event->data, $typed));
    }

    /**
     * A streaming client over `$answers`, backing off briefly.
     *
     * @param Answer ...$answers
     * @return array{HttpClient, FakeTransport}
     */
    private static function streaming(array|RuntimeException ...$answers): array
    {
        $fake = self::fake(...$answers);
        return [new HttpClient('http://hashinbox.test', transport: $fake, backoff: 0.01, backoffMax: 0.02), $fake];
    }

    /**
     * The `cursor` each request sent, null: none.
     *
     * @return list<?string>
     */
    private static function cursors(FakeTransport $fake): array
    {
        return array_map(static function (array $request): ?string {
            parse_str((string) parse_url($request['url'], PHP_URL_QUERY), $query);
            $cursor = $query['cursor'] ?? null;
            return is_string($cursor) ? $cursor : null;
        }, $fake->sent);
    }

    public function testAStreamGoesOnAcrossWindowsFromItsCursor(): void
    {
        [$api, $fake] = self::streaming(
            [200, ["id: 1\ndata: {\"n\":1}\n\n", "id: 2\ndata: {\"n\":2}\n\n", "event: close\ndata: {}\nretry: 0\n\n"]],
            [200, ["id: 3\ndata: {\"n\":3}\n\nevent: close\ndata: {}\n\n"]],
            [200, "id: 4\nevent: found\ndata: {\"n\":4}\n\n"],
        );
        $stream = $api->stream(new LogsStreamRequest(level: 'warn'));
        $read = array_map(static fn($event): mixed => $event->data, iterator_to_array($stream, false));
        self::assertSame([['n' => 1], ['n' => 2], ['n' => 3], ['n' => 4]], $read);
        self::assertSame('4', $stream->cursor());
        self::assertSame([null, '2', '3'], self::cursors($fake), 'each window from the last id; ended without close');
        self::assertStringContainsString('level=warn', $fake->sent[1]['url'], 'the filters kept');
        self::assertArrayNotHasKey('Last-Event-ID', $fake->sent[1]['headers']);
    }

    public function testStopEndsAStreamWithoutReconnecting(): void
    {
        $window = [200, "id: 1\ndata: {}\n\nid: 2\ndata: {}\n\nevent: close\ndata: {}\n\n"];
        [$api, $fake] = self::streaming($window, $window, $window);
        $handle = logsStream($api);
        $read = [];
        foreach ($handle as $event) {
            $read[] = $event->id;
            if (count($read) === 3) {
                $handle->stop();
            }
        }
        self::assertSame(['1', '2', '1'], $read);
        self::assertCount(2, $fake->sent);
        self::assertSame([], iterator_to_array($handle, false), 'stopped for good');
        self::assertCount(2, $fake->sent);
    }

    public function testAStreamBacksOffOnErrorsAndThrowsARefusal(): void
    {
        $error = '{"kind": "unavailable", "message": "down"}';
        [$api, $fake] = self::streaming(
            [503, $error],
            new RuntimeException('curl: reset'),
            [200, "id: 7\nevent: entry\ndata: {}\n\nevent: close\ndata: {}\n\n"],
            [401, '{"kind": "unauthenticated", "message": "refused", "reason": "session_revoked"}'],
        );
        $started = microtime(true);
        $handle = logsStream($api, new LogsStreamRequest(cursor: '5'));
        $read = [];
        try {
            foreach ($handle as $event) {
                $read[] = $event->event;
            }
            self::fail('a 401 is thrown');
        } catch (ApiError $refused) {
            self::assertSame(401, $refused->status);
        }
        self::assertSame(['entry'], $read);
        self::assertGreaterThanOrEqual(0.03, microtime(true) - $started, 'waited 0.01 s, then 0.02 s');
        self::assertCount(4, $fake->sent);
        self::assertSame(['5', '5', '5', '7'], self::cursors($fake), "the caller's cursor first, then the last id");
        self::assertSame(1, substr_count($fake->sent[3]['url'], 'cursor='), 'overridden, not repeated');
    }
}
