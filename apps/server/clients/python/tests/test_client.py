"""HttpClient and its middleware against a mock transport: URLs, bearer,
errors, 401 rules, login, two-factor, SSE."""

import asyncio
import itertools
import json
import time
from collections.abc import Callable
from typing import Any

import httpx
import pytest

from hashinbox import (
    ApiError,
    CreateSessionRequest,
    CreateWalletRequest,
    Details,
    Header,
    HttpClient,
    KeyRevokeRequest,
    Kind,
    LogsStreamRequest,
    Middleware,
    Reason,
    Retry,
    Sent,
    Session,
    SessionCreateRequest,
    SessionDeleteRequest,
    SessionStore,
    TwoFactorStopRequest,
    VersionGetRequest,
    WalletGetRequest,
    WalletsCreateRequest,
    WalletsListRequest,
    logs_stream,
    renew,
    session,
    session_create,
    session_delete,
    token,
    totp,
    wallet_get,
    wallets_create,
)

from .golden import load

VECTORS = load("session.json")
USER = Session.parse(VECTORS["user"]["token"])
WALLET: dict[str, Any] = {
    "id": "ethereum.mainnet.0xabc",
    "chain": "ethereum",
    "network": "mainnet",
    "address": "0xabc",
    "external_id": None,
    "indexes": {},
    "keyed": True,
    "tags": [],
}
ISSUED = {
    "token": VECTORS["user"]["token"],
    "expires_at": 1,
    "user": {
        "id": "u",
        "email": "u@example.com",
        "name": "U",
        "login": True,
        "recovery": False,
        "scopes": {},
        "created_at": 0,
    },
}
LOGIN = SessionCreateRequest(body=CreateSessionRequest(email="a@b", password="p"))

Answer = httpx.Response | Callable[[], httpx.Response]


def fake(*answers: Answer, **options: Any) -> tuple[HttpClient, list[httpx.Request]]:
    """A client answering each call with the next of `answers` (a callable
    may raise), and what it was sent."""
    queue, sent = list(answers), []

    def handler(request: httpx.Request) -> httpx.Response:
        sent.append(request)
        assert queue, f"unexpected call {request.url}"
        answer = queue.pop(0)
        return answer() if callable(answer) else answer

    http = httpx.AsyncClient(transport=httpx.MockTransport(handler))
    return HttpClient("http://h.test/", http=http, **options), sent


def stored(
    store: SessionStore, *answers: Answer
) -> tuple[HttpClient, list[httpx.Request]]:
    """A client of `store`'s session, two-factor and renewal."""
    api, sent = fake(*answers)
    return api.use(totp(store)).use(session(store)).use(renew(store)), sent


def unauthenticated(reason: str) -> httpx.Response:
    error = {"kind": "unauthenticated", "message": reason, "reason": reason}
    return httpx.Response(401, json=error)


def auth(request: httpx.Request) -> str | None:
    value: str | None = request.headers.get("Authorization")
    return value


async def test_send_builds_the_url_query_and_body_and_sends_the_bearer() -> None:
    api, sent = fake(
        httpx.Response(201, json=WALLET),
        httpx.Response(200, json={"items": [], "next_cursor": None}),
        httpx.Response(204),
    )
    api.use(token(USER.token))
    body = CreateWalletRequest(chain="ethereum", network="mainnet")
    wallet = await wallets_create(api, WalletsCreateRequest(body=body))
    assert wallet.address == "0xabc"
    assert await api.send(WalletsListRequest(limit=5)) == {
        "items": [],
        "next_cursor": None,
    }
    assert await api.send(KeyRevokeRequest(id="hip/a b")) is None
    post, get, delete = sent
    assert post.url.path == "/api/org/wallets"
    assert json.loads(post.content) == {"chain": "ethereum", "network": "mainnet"}
    assert post.headers["Content-Type"] == "application/json"
    assert auth(post) == f"Bearer {USER.token}"
    assert str(get.url) == "http://h.test/api/org/wallets?limit=5"
    assert delete.method == "DELETE"
    assert delete.url.raw_path == b"/api/org/keys/hip%2Fa%20b"


async def test_an_error_body_is_an_api_error_and_any_401_drops_the_session() -> None:
    sessions: list[Session | None] = []
    store = SessionStore(session=USER, on_session=sessions.append)
    api, sent = stored(
        store,
        httpx.Response(404, json={"kind": "not_found", "message": "no such wallet"}),
        unauthenticated("wrong_credentials"),
        unauthenticated("session_expired"),
    )
    with pytest.raises(ApiError) as raised:
        await wallet_get(api, WalletGetRequest(id="a.b.c"))
    error = raised.value
    assert (error.status, error.kind, error.message) == (
        404,
        Kind.NOT_FOUND,
        "no such wallet",
    )
    assert store.session == USER
    with pytest.raises(ApiError, match="wrong_credentials"):
        await wallet_get(api, WalletGetRequest(id="a.b.c"))
    assert store.session is None
    with pytest.raises(ApiError, match="session_expired"):
        await wallet_get(api, WalletGetRequest(id="a.b.c"))
    assert auth(sent[2]) is None
    assert sessions == [None]


async def test_login_sends_no_bearer_and_the_caller_keeps_the_session() -> None:
    store = SessionStore(session=USER)
    api, sent = stored(
        store,
        unauthenticated("totp_required"),
        httpx.Response(200, json=ISSUED),
        httpx.Response(204),
    )
    with pytest.raises(ApiError) as raised:
        await session_create(api, LOGIN)
    assert raised.value.reason == Reason.TOTP_REQUIRED
    assert store.session == USER
    issued = await session_create(api, LOGIN)
    store.session = Session.parse(issued.token)
    assert auth(sent[0]) is None and auth(sent[1]) is None
    assert json.loads(sent[1].content) == {"email": "a@b", "password": "p"}
    await session_delete(api, SessionDeleteRequest(all=True))
    assert str(sent[2].url) == "http://h.test/api/session?all=true"
    assert auth(sent[2]) == f"Bearer {ISSUED['token']}"


async def test_an_answers_x_session_becomes_the_stores_session() -> None:
    renewed = VECTORS["sessions"][0]["token"]
    sessions: list[Session | None] = []
    store = SessionStore(session=USER, on_session=sessions.append)
    api, sent = stored(
        store,
        httpx.Response(200, json=WALLET, headers={Header.SESSION: renewed}),
        httpx.Response(200, json=WALLET),
    )
    await wallet_get(api, WalletGetRequest(id="a.b.c"))
    assert store.session is not None and store.session.token == renewed
    assert [s.token if s else None for s in sessions] == [renewed]
    await wallet_get(api, WalletGetRequest(id="a.b.c"))
    assert auth(sent[1]) == f"Bearer {renewed}"


async def test_totp_required_asks_and_retries_and_a_wrong_code_asks_again() -> None:
    asked: list[str | None] = []
    codes = ["111111", "222222"]

    async def code(sent: Sent, error: ApiError) -> str | None:
        asked.append(error.reason)
        return codes.pop(0)

    store = SessionStore(session=USER, totp=code)
    api, sent = stored(
        store,
        unauthenticated("totp_required"),
        unauthenticated("wrong_credentials"),
        httpx.Response(204),
    )
    await api.send(TwoFactorStopRequest())
    assert asked == ["totp_required", "wrong_credentials"]
    bearer = f"Bearer {USER.token}"
    assert [(auth(r), r.headers.get(Header.TOTP)) for r in sent] == [
        (bearer, None),
        (bearer, "111111"),
        (bearer, "222222"),
    ]
    assert store.session == USER


async def test_a_cancelled_code_raises_the_401_and_keeps_the_session() -> None:
    codes: list[str | None] = ["111111", None]

    async def code(sent: Sent, error: ApiError) -> str | None:
        return codes.pop(0)

    store = SessionStore(session=USER, totp=code)
    api, sent = stored(
        store, unauthenticated("totp_required"), unauthenticated("wrong_credentials")
    )
    with pytest.raises(ApiError) as raised:
        await api.send(TwoFactorStopRequest())
    assert (raised.value.status, raised.value.reason) == (401, "wrong_credentials")
    assert len(sent) == 2
    assert store.session == USER


async def test_a_logins_totp_required_asks_too_a_wrong_password_raises() -> None:
    asked = 0

    async def code(sent: Sent, error: ApiError) -> str | None:
        nonlocal asked
        asked += 1
        return "123456"

    store = SessionStore(totp=code)
    api, sent = stored(
        store,
        unauthenticated("totp_required"),
        httpx.Response(200, json=ISSUED),
        unauthenticated("wrong_credentials"),
    )
    issued = await session_create(api, LOGIN)
    assert issued.token == ISSUED["token"]
    assert [(auth(r), r.headers.get(Header.TOTP)) for r in sent] == [
        (None, None),
        (None, "123456"),
    ]
    assert json.loads(sent[1].content) == {"email": "a@b", "password": "p"}
    with pytest.raises(ApiError, match="wrong_credentials"):
        await session_create(api, LOGIN)
    assert asked == 1


async def test_any_other_401_for_the_session_logs_out() -> None:
    async def code(sent: Sent, error: ApiError) -> str | None:
        raise AssertionError("asked")

    store = SessionStore(session=USER, totp=code)
    api, _ = stored(store, unauthenticated("session_expired"))
    with pytest.raises(ApiError, match="session_expired"):
        await wallet_get(api, WalletGetRequest(id="a.b.c"))
    assert store.session is None


async def test_a_call_returns_only_after_every_hook_of_every_attempt() -> None:
    done: list[int] = []

    class Again(Middleware):
        async def after(
            self, sent: Sent, response: httpx.Response, retry: Retry
        ) -> httpx.Response | None:
            if "X-Again" not in sent.headers:
                sent.headers["X-Again"] = "1"
                retry(sent)  # not awaited
            return None

    class Slow(Middleware):
        async def after(
            self, sent: Sent, response: httpx.Response, retry: Retry
        ) -> httpx.Response | None:
            await asyncio.sleep(0.005)
            done.append(response.json()["n"])
            return None

    api, sent = fake(
        httpx.Response(200, json={"n": 1}), httpx.Response(200, json={"n": 2})
    )
    api.use(Again()).use(Slow())
    assert await api.send(VersionGetRequest()) == {"n": 1}
    assert len(sent) == 2
    assert done == [1, 2]


async def test_a_timeout_a_network_error_a_cancel_each_its_kind() -> None:
    def slow() -> httpx.Response:
        raise httpx.ReadTimeout("timed out")

    def down() -> httpx.Response:
        raise httpx.ConnectError("refused")

    api, _ = fake(slow, down)
    with pytest.raises(ApiError) as raised:
        await api.send(VersionGetRequest())
    assert raised.value.kind == Kind.DEADLINE_EXCEEDED
    with pytest.raises(ApiError) as raised:
        await api.send(VersionGetRequest())
    assert (raised.value.kind, raised.value.message) == (Kind.UNAVAILABLE, "refused")
    assert isinstance(raised.value.__cause__, httpx.ConnectError)

    class Hang(Middleware):
        async def before(self, sent: Sent) -> None:
            await asyncio.Event().wait()

    hung, _ = fake()
    call = asyncio.create_task(hung.use(Hang()).send(VersionGetRequest()))
    await asyncio.sleep(0)
    call.cancel()
    with pytest.raises(asyncio.CancelledError):
        await call


def test_wrap_keeps_an_api_error_and_wraps_anything_else() -> None:
    refused = ApiError(
        "no", kind=Kind.UNAUTHENTICATED, reason="totp_required", status=401
    )
    assert ApiError.wrap(refused) is refused
    assert ApiError.wrap(refused).reason == Reason.TOTP_REQUIRED

    plain = ValueError("bad")
    error = ApiError.wrap(plain)
    assert (error.status, error.kind, error.reason, error.message) == (
        0,
        Kind.UNKNOWN,
        None,
        "bad",
    )
    assert error.__cause__ is plain
    assert ApiError.wrap(plain, Kind.UNAVAILABLE).kind == Kind.UNAVAILABLE

    odd = ApiError.wrap("odd")
    assert (odd.status, odd.kind, odd.reason, odd.message) == (
        0,
        Kind.UNKNOWN,
        None,
        "odd",
    )

    made = ApiError("made")
    assert (made.status, made.kind, made.reason, made.details) == (
        0,
        Kind.UNAVAILABLE,
        None,
        Details(),
    )


async def test_answers_read_as_errors() -> None:
    for case in load("error.json")["answers"]:
        api, _ = fake(httpx.Response(case["status"], text=case["body"]))
        with pytest.raises(ApiError) as raised:
            await api.send(VersionGetRequest())
        error = raised.value
        got = {
            "status": error.status,
            "kind": error.kind,
            "message": error.message,
            "reason": error.reason,
            "details": error.details.to_json(),
        }
        assert got == case["error"], case["body"]


async def test_a_stream_yields_its_events() -> None:
    body = (
        b": keep-alive\n\n"
        b'data: {"id": 0}\n\n'
        b"event: missed\r\n"
        b'data: {"missed": 2}\r\n\r\n'
    )

    def answer() -> httpx.Response:
        return httpx.Response(200, content=body)

    api, sent = fake(answer, answer)
    api.use(token(USER.token))
    raw = [event async for event in logs_stream(api, LogsStreamRequest())]
    typed = [event async for event in api.stream(LogsStreamRequest())]
    assert [event.event for event in raw] == ["message", "missed"]
    assert [event.data for event in typed] == [{"id": 0}, {"missed": 2}]
    assert sent[0].headers["Accept"] == "text/event-stream"
    assert auth(sent[0]) == f"Bearer {USER.token}"


CLOSE = b"event: close\ndata: {}\nretry: 0\n\n"


def entries(*ids: int) -> bytes:
    return b"".join(f'data: {{"n": {n}}}\nid: {n}\n\n'.encode() for n in ids)


async def test_a_stream_reconnects_each_window_after_its_last_event() -> None:
    api, sent = fake(
        httpx.Response(200, content=entries(1, 2) + CLOSE),
        httpx.Response(200, content=entries(3) + CLOSE),
        httpx.Response(200, content=entries(4)),
    )
    async with api:
        handle = logs_stream(api, LogsStreamRequest(cursor="0"))
        read = [json.loads(event.data)["n"] async for event in handle]
    assert read == [1, 2, 3, 4]
    cursors = [request.url.params.get("cursor") for request in sent]
    assert cursors == ["0", "2", "3"], "the caller's own cursor first"
    assert all("Last-Event-ID" not in request.headers for request in sent)
    assert handle.cursor == "4"


async def test_stop_ends_a_stream_for_good() -> None:
    calls = 0

    def window() -> httpx.Response:
        nonlocal calls
        calls += 1
        return httpx.Response(200, content=entries(calls) + CLOSE)

    api, _ = fake(window, window, window)
    async with api:
        read = []
        async with api.stream(LogsStreamRequest()) as handle:
            async for event in handle:
                read.append(event.data["n"])
                if len(read) == 2:
                    await handle.stop()
    assert read == [1, 2]
    assert calls == 2


async def test_a_failed_connect_backs_off_and_a_refused_one_raises() -> None:
    at: list[float] = []

    def timed(answer: Answer) -> Callable[[], httpx.Response]:
        def call() -> httpx.Response:
            at.append(time.monotonic())
            return answer() if callable(answer) else answer

        return call

    def down() -> httpx.Response:
        raise httpx.ConnectError("refused")

    answers: list[Answer] = [
        httpx.Response(503, json={"kind": "unavailable", "message": "down"}),
        down,
        httpx.Response(200, content=entries(1) + CLOSE),
        httpx.Response(401, json={"kind": "unauthenticated", "message": "no"}),
    ]
    api, sent = fake(*map(timed, answers), backoff=0.05, max_backoff=0.08)
    read = []
    async with api:
        with pytest.raises(ApiError) as refused:
            async for event in logs_stream(api, LogsStreamRequest()):
                read.append(event.id)
    assert read == ["1"]
    assert refused.value.status == 401
    assert sent[3].url.params.get("cursor") == "1"
    waits = [later - earlier for earlier, later in itertools.pairwise(at)]
    assert waits[0] >= 0.05 and waits[1] >= 0.08, waits
    assert waits[2] < 0.05, "a window's close reconnects at once"
