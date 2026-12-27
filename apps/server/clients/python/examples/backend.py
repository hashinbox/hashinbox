"""A backend holding a key: it creates a wallet for a customer, then issues
that customer's browser a 15-minute token reading only that wallet. The
secret stays here; it signs the backend's own session too. The machine's
clock must be roughly right (the server takes an `iat` at most 60 s ahead).

    HASHINBOX_URL=… HASHINBOX_KEY_ID=hip/… HASHINBOX_KEY_SECRET=his/… \
        python examples/backend.py
"""

import asyncio
import os

from hashinbox import (
    CreateWalletRequest,
    HttpClient,
    Secret,
    SessionStore,
    WalletsCreateRequest,
    escape_id,
    session,
    wallets_create,
)


async def main() -> None:
    secret = Secret.parse(
        os.environ["HASHINBOX_KEY_ID"], os.environ["HASHINBOX_KEY_SECRET"]
    )
    # The backend's own session (covered by the key's scopes); sign anew
    # before it ends.
    store = SessionStore(session=secret.issue("com.hashinbox.org.wallets", ttl=3600))
    api = HttpClient(os.environ["HASHINBOX_URL"]).use(session(store))
    async with api:
        body = CreateWalletRequest(
            chain="ethereum", network="mainnet", external_id="customer-1"
        )
        wallet = await wallets_create(api, WalletsCreateRequest(body=body))
    scope = f"com.hashinbox.org.wallets[{escape_id(wallet.id)}]:read"
    token = secret.issue(scope, subject="customer-1", ttl=15 * 60)
    print(wallet.id)
    print(token.token)


if __name__ == "__main__":
    asyncio.run(main())
