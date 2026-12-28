"""Against a running server: `HASHINBOX_URL`, and `HASHINBOX_KEY_ID` with
`HASHINBOX_KEY_SECRET` for the calls a key makes."""

import os

import pytest

from hashinbox import (
    HttpClient,
    Secret,
    SessionStore,
    assets_list,
    health_get,
    session,
)

URL = os.environ.get("HASHINBOX_URL")

pytestmark = pytest.mark.skipif(URL is None, reason="HASHINBOX_URL is not set")


async def test_health() -> None:
    assert URL is not None
    async with HttpClient(URL) as api:
        await health_get(api)


async def test_a_key_session() -> None:
    assert URL is not None
    id, value = (
        os.environ.get("HASHINBOX_KEY_ID"),
        os.environ.get("HASHINBOX_KEY_SECRET"),
    )
    if id is None or value is None:
        pytest.skip("HASHINBOX_KEY_ID and HASHINBOX_KEY_SECRET are not set")
    store = SessionStore(session=Secret.parse(id, value).issue())
    async with HttpClient(URL).use(session(store)) as api:
        await assets_list(api)
        assert store.session is not None and store.session.issuer == id
