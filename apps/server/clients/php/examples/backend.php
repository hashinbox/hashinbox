<?php

/**
 * A backend holding a key: it creates a wallet for a customer, then issues
 * that customer's browser a 15-minute token reading only that wallet. The
 * secret stays here; it signs the backend's own session too. The machine's
 * clock must be roughly right (the server takes an `iat` at most 60 s ahead).
 *
 *     HASHINBOX_URL=… HASHINBOX_KEY_ID=hip/… HASHINBOX_KEY_SECRET=his/… php examples/backend.php
 */

declare(strict_types=1);

namespace Hashinbox\Examples;

use Hashinbox\CreateWalletRequest;
use Hashinbox\HttpClient;
use Hashinbox\Middleware;
use Hashinbox\Scope;
use Hashinbox\Scopes;
use Hashinbox\Secret;
use Hashinbox\SessionStore;
use Hashinbox\WalletsCreateRequest;

use function Hashinbox\walletsCreate;

require __DIR__ . '/../vendor/autoload.php';

$secret = Secret::parse((string) getenv('HASHINBOX_KEY_ID'), (string) getenv('HASHINBOX_KEY_SECRET'));
// The backend's own session (covered by the key's scopes); sign anew before it ends.
$store = new SessionStore($secret->issue(Scopes::parse('com.hashinbox.org.wallets'), ttl: 3600));
$api = (new HttpClient((string) getenv('HASHINBOX_URL')))->use(Middleware::session($store));
$body = new CreateWalletRequest(chain: 'ethereum', network: 'mainnet', externalId: 'customer-1');
$wallet = walletsCreate($api, new WalletsCreateRequest($body));
$scope = Scope::fill('com.hashinbox.org.wallets[{id}]:read', ['id' => $wallet->id]);
$token = $secret->issue(Scopes::parse($scope), subject: 'customer-1', ttl: 15 * 60);
echo $wallet->id, "\n", $token->token, "\n";
