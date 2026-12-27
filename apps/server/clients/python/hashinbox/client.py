"""Hand-written: what the generated operations (operations.py) and models
(models.py) use, and `HttpClient`, the client over httpx. cligen (via
apps/server/build.rs) writes those two files beside this; it never touches
this file."""

from __future__ import annotations

import asyncio
import contextlib
import json
from collections.abc import AsyncIterator, Awaitable, Callable
from dataclasses import dataclass
from types import TracebackType
from typing import Any, Generic, Protocol, Self, TypeVar
from urllib.parse import quote

import httpx

from .scope import escape_id, fill

__all__ = [
    "ApiError",
    "Client",
    "Event",
    "Granted",
    "HttpClient",
    "Middleware",
    "Operation",
    "RawEvent",
    "Reason",
    "Request",
    "Retry",
    "Sent",
    "Stream",
    "Streamer",
    "can",
    "path",
    "scopes",
]

T = TypeVar("T")
U = TypeVar("U")


@dataclass(frozen=True, kw_only=True)
class Operation:
    """An operation's static description."""

    id: str
    method: str
    # The path template: `/api/org/wallets/{id}`.
    path: str
    # The scope templates.
    templates: tuple[str, ...] = ()


class Request(Protocol):
    """An operation's input, as each generated request dataclass gives it."""

    def operation(self) -> Operation: ...

    def params(self) -> dict[str, str]:
        """The path parameters by name."""
        return {}

    def query(self) -> list[tuple[str, str]]:
        """The query pairs."""
        return []

    def content(self) -> str | None:
        """The JSON body; None when none."""
        return None


class Granted(Protocol):
    """What holds scopes: a `Session`'s or a key's `Scopes`."""

    def covers(self, scope: str) -> bool: ...


@dataclass(frozen=True, kw_only=True)
class RawEvent:
    """One server-sent event, as read."""

    event: str
    data: str
    id: str | None = None


@dataclass(frozen=True)
class Event(Generic[T]):
    """One event of a stream, its data decoded."""

    event: str
    data: T
    id: str | None = None


class Client(Protocol):
    """Sends a request: its 2xx body decoded (None when empty), else an
    `ApiError`."""

    async def send(self, request: Request) -> Any: ...


class Streamer(Protocol):
    """Opens a request as a stream of events."""

    def open(self, request: Request) -> Stream[RawEvent]: ...


def path(request: Request) -> str:
    """The request's path, each `{name}` its parameter, URL-escaped."""
    params = request.params()
    return fill(request.operation().path, params, lambda value: quote(value, safe=""))


def scopes(request: Request) -> list[str]:
    """The scopes the request needs, each hole escaped."""
    templates = request.operation().templates
    return [fill(template, request.params(), escape_id) for template in templates]


def can(granted: Granted, request: Request) -> bool:
    """Whether `granted` holds every scope the request needs."""
    return all(granted.covers(scope) for scope in scopes(request))


def text(value: object) -> str:
    """`value` as path or query text."""
    if isinstance(value, bool):
        return "true" if value else "false"
    return str(value)


def encode(value: Any) -> Any:
    """`value` as JSON: models through their `to_json`."""
    if hasattr(value, "to_json"):
        return value.to_json()
    if isinstance(value, list):
        return [encode(item) for item in value]
    if isinstance(value, dict):
        return {key: encode(item) for key, item in value.items()}
    return value


def dump(value: Any) -> str:
    """`value` as JSON text."""
    return json.dumps(encode(value))


def data(raw: RawEvent) -> Any:
    """A raw event's data, decoded."""
    return json.loads(raw.data)


def optional(decode: Callable[[Any], T], value: Any) -> T | None:
    """`value` decoded, unless None."""
    return None if value is None else decode(value)


def array(decode: Callable[[Any], T], value: Any) -> list[T]:
    """Each item of `value` decoded."""
    return [decode(item) for item in value]


def mapping(decode: Callable[[Any], T], value: Any) -> dict[str, T]:
    """Each value of `value` decoded."""
    return {key: decode(item) for key, item in value.items()}


def first(value: Any, *decoders: Callable[[Any], object]) -> Any:
    """`value` decoded by the first of `decoders` that takes it."""
    for decode in decoders:
        try:
            return decode(value)
        except (KeyError, TypeError, ValueError, AttributeError):
            continue
    raise ValueError("no variant fits")


# A connect of a `Stream`: the request sent anew, with the last event id
# read, if any, as its `cursor`; its 2xx streaming response.
Connect = Callable[[str | None], Awaitable[httpx.Response]]


class Stream(Generic[T]):
    """A stream's events across the server's windows: an async iterator, and
    `async with` or `await stop()` to end it. The server ends each answer
    after its window (15 s) with `event: close`; the stream then reconnects
    at once, sending the last event id read (`cursor`) as the query's
    `cursor` (the caller's own, if any, on the first connect), and goes on. An answer that ends without `close` ends
    the stream: it is done. A failed connect (a transport error, a 5xx or
    429) or an answer cut short reconnects after `backoff` seconds, doubled
    each time up to `max_backoff`, reset by a 2xx; any other non-2xx raises
    its `ApiError`. Until `stop()`, it keeps reconnecting."""

    def __init__(
        self,
        connect: Connect,
        decode: Callable[[RawEvent], T | None],
        *,
        backoff: float = 0.5,
        max_backoff: float = 8.0,
    ) -> None:
        self._connect = connect
        self._decode = decode
        self.backoff = backoff
        self.max_backoff = max_backoff
        # The id of the last event read, sent as `?cursor=` on reconnecting.
        self.cursor: str | None = None
        self._stopped = asyncio.Event()
        self._response: httpx.Response | None = None

    def map(self, decode: Callable[[T], U | None]) -> Stream[U]:
        """Its events decoded by `decode`, each it answers None for skipped."""
        own = self._decode

        def both(raw: RawEvent) -> U | None:
            value = own(raw)
            return None if value is None else decode(value)

        return Stream(
            self._connect, both, backoff=self.backoff, max_backoff=self.max_backoff
        )

    async def stop(self) -> None:
        """Ends it for good: no reconnect, the current answer closed."""
        self._stopped.set()
        if self._response is not None:
            await self._response.aclose()

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        trace: TracebackType | None,
    ) -> None:
        await self.stop()

    async def __aiter__(self) -> AsyncIterator[T]:
        delay = self.backoff
        while not self._stopped.is_set():
            try:
                response = await self._connect(self.cursor)
            except ApiError as error:
                if not _retried(error):
                    raise
            else:
                delay = self.backoff
                self._response = response
                try:
                    async for raw in _events(response.aiter_lines()):
                        if raw.id:
                            self.cursor = raw.id
                        if raw.event == "close":
                            break
                        value = self._decode(raw)
                        if value is not None:
                            yield value
                        if self._stopped.is_set():
                            return
                    else:
                        return
                    continue
                except (httpx.TransportError, httpx.StreamError):
                    pass
                finally:
                    self._response = None
                    await response.aclose()
            if self._stopped.is_set():
                return
            try:
                await asyncio.wait_for(self._stopped.wait(), delay)
            except TimeoutError:
                pass
            delay = min(delay * 2, self.max_backoff)


def _retried(error: ApiError) -> bool:
    """Whether a failed connect is tried again: no answer (a network
    error), a 5xx or a 429."""
    return error.status == 0 or error.status >= 500 or error.status == 429


def _raw(raw: RawEvent) -> RawEvent:
    return raw


# The models import the helpers above from this module, and the error the
# models, so these come after.
from .error import ApiError, Reason
from .models import Kind


@dataclass(kw_only=True)
class Sent:
    """A request about to be sent, as middleware sees and edits it."""

    operation: Operation
    # The operation's request: its path, query and body.
    request: Request
    url: httpx.URL
    headers: httpx.Headers
    # The JSON body; None when none.
    body: str | None = None


# Sends a `Sent` (edited or not) through the whole chain again: its final
# response.
Retry = Callable[[Sent], Awaitable[httpx.Response]]


class Middleware:
    """What an `HttpClient` runs around each request: every `before` in the
    order `use` added them (to edit the headers, or refuse it by raising),
    then the request, then every `after` in that order, each handed the
    response the one before returned (to inspect it, keep what it says, or
    replace it: None keeps it). `retry(sent)` sends `sent` through the
    whole chain again and resolves to its final response; a middleware that
    retries guards against its own loops. A call returns only once every
    hook of every attempt has. Both do nothing here: override either."""

    async def before(self, sent: Sent) -> None:
        return None

    async def after(
        self, sent: Sent, response: httpx.Response, retry: Retry
    ) -> httpx.Response | None:
        return None


class HttpClient:
    """The hashinbox API over httpx: the `Client` and `Streamer` of every
    generated operation. Sessions are middleware (`use`): see `session`,
    `totp`, `renew`, `token`.

    - `http`: an httpx.AsyncClient to send with (its transport, proxies,
      default headers); not closed by this one.
    - `timeout`: seconds each phase of a call may take (a stream's reads
      wait as long as it takes).
    - `backoff`, `max_backoff`: a stream's waits, seconds, before it
      reconnects after a failure (see `Stream`).
    """

    def __init__(
        self,
        base_url: str,
        *,
        http: httpx.AsyncClient | None = None,
        timeout: float = 30.0,
        backoff: float = 0.5,
        max_backoff: float = 8.0,
    ) -> None:
        self.base_url = base_url.rstrip("/")
        self._owned = http is None
        self._http = http or httpx.AsyncClient()
        self._timeout = timeout
        self._backoff = (backoff, max_backoff)
        self._middleware: list[Middleware] = []

    async def __aenter__(self) -> Self:
        return self

    async def __aexit__(
        self,
        kind: type[BaseException] | None,
        error: BaseException | None,
        trace: TracebackType | None,
    ) -> None:
        await self.aclose()

    async def aclose(self) -> None:
        """Closes its httpx client, when it made it."""
        if self._owned:
            await self._http.aclose()

    def use(self, middleware: Middleware) -> Self:
        """Adds `middleware` after those added before."""
        self._middleware.append(middleware)
        return self

    async def send(self, request: Request) -> Any:
        """`request` sent through the middleware: its 2xx body decoded (None
        when empty), else an `ApiError`."""
        try:
            response = await self._exchange(request)
            return response.json() if response.content else None
        except ApiError:
            raise
        except Exception as error:
            raise ApiError.wrap(error) from error

    def open(self, request: Request) -> Stream[RawEvent]:
        """`request`'s server-sent events, as read, reconnecting each window
        until it is done or stopped (see `Stream`); each connect runs the
        middleware."""

        async def connect(cursor: str | None) -> httpx.Response:
            try:
                return await self._exchange(request, stream=True, cursor=cursor)
            except ApiError:
                raise
            except Exception as error:
                raise ApiError.wrap(error) from error

        backoff, max_backoff = self._backoff
        return Stream(connect, _raw, backoff=backoff, max_backoff=max_backoff)

    def stream(self, request: Request) -> Stream[Event[Any]]:
        """`request`'s server-sent events, their data decoded from JSON."""
        return self.open(request).map(lambda raw: Event(raw.event, data(raw), raw.id))

    def _prepare(self, request: Request, stream: bool, cursor: str | None) -> Sent:
        """`request` as a `Sent`, middleware not run yet; with `cursor`, that
        as its query's `cursor` (in place of its own)."""
        query = request.query()
        if cursor is not None:
            query = [pair for pair in query if pair[0] != "cursor"]
            query.append(("cursor", cursor))
        headers = httpx.Headers(
            {"Accept": "text/event-stream" if stream else "application/json"}
        )
        content = request.content()
        if content is not None:
            headers["Content-Type"] = "application/json"
        return Sent(
            operation=request.operation(),
            request=request,
            url=httpx.URL(self.base_url + path(request), params=tuple(query)),
            headers=headers,
            body=content,
        )

    async def _exchange(
        self, request: Request, *, stream: bool = False, cursor: str | None = None
    ) -> httpx.Response:
        """`request` through the middleware: its 2xx response, else its
        `ApiError` raised."""
        attempts: list[asyncio.Task[httpx.Response]] = []

        def retry(again: Sent) -> Awaitable[httpx.Response]:
            attempt = asyncio.create_task(self._attempt(again, stream, retry))
            attempts.append(attempt)
            return attempt

        try:
            response = await self._attempt(
                self._prepare(request, stream, cursor), stream, retry
            )
            # Each retry, those started while waiting too.
            for attempt in attempts:
                with contextlib.suppress(Exception):
                    await attempt
        finally:
            for attempt in attempts:
                attempt.cancel()
        if response.is_success:
            return response
        error = await ApiError.from_response(response)
        await response.aclose()
        raise error

    async def _attempt(self, sent: Sent, stream: bool, retry: Retry) -> httpx.Response:
        """One attempt of `sent`: every `before`, the request, every
        `after`."""
        for middleware in self._middleware:
            await middleware.before(sent)
        timeout = httpx.Timeout(self._timeout, read=None if stream else self._timeout)
        built = self._http.build_request(
            sent.operation.method,
            sent.url,
            headers=sent.headers,
            content=None if sent.body is None else sent.body.encode(),
            timeout=timeout,
        )
        try:
            response = await self._http.send(built, stream=stream)
        except httpx.TimeoutException as error:
            raise ApiError.wrap(error, Kind.DEADLINE_EXCEEDED) from error
        except httpx.TransportError as error:
            raise ApiError.wrap(error, Kind.UNAVAILABLE) from error
        for middleware in self._middleware:
            response = await middleware.after(sent, response, retry) or response
        return response


async def _events(lines: AsyncIterator[str]) -> AsyncIterator[RawEvent]:
    """The events of a `text/event-stream` body's lines."""
    event: str | None = None
    id: str | None = None
    buffer: list[str] = []
    async for line in lines:
        if not line:
            if buffer:
                yield RawEvent(event=event or "message", data="\n".join(buffer), id=id)
            event, buffer = None, []
            continue
        name, _, value = line.partition(":")
        if not name:
            continue
        value = value.removeprefix(" ")
        if name == "event":
            event = value
        elif name == "data":
            buffer.append(value)
        elif name == "id":
            id = value
