package hashinbox

import (
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/http/httptest"
	"net/url"
	"strings"
	"sync"
	"testing"
	"time"
)

// seen is what a test server was sent.
type seen struct {
	mu       sync.Mutex
	requests []string // "METHOD escaped-path?query body"
	bearers  []string
	totps    []string
}

func (s *seen) add(r *http.Request) {
	body, _ := io.ReadAll(r.Body)
	s.mu.Lock()
	defer s.mu.Unlock()
	line := r.Method + " " + r.URL.EscapedPath()
	if r.URL.RawQuery != "" {
		line += "?" + r.URL.RawQuery
	}
	if len(body) > 0 {
		line += " " + string(body)
	}
	s.requests = append(s.requests, line)
	s.bearers = append(s.bearers, strings.TrimPrefix(r.Header.Get("Authorization"), "Bearer "))
	s.totps = append(s.totps, r.Header.Get(HeaderTOTP))
}

// serve is a test server answering with handle, recording each request.
func serve(t *testing.T, handle func(w http.ResponseWriter, r *http.Request, n int)) (*httptest.Server, *seen) {
	t.Helper()
	s := &seen{}
	server := httptest.NewServer(http.HandlerFunc(func(w http.ResponseWriter, r *http.Request) {
		s.add(r)
		s.mu.Lock()
		n := len(s.requests)
		s.mu.Unlock()
		handle(w, r, n)
	}))
	t.Cleanup(server.Close)
	return server, s
}

func answer(w http.ResponseWriter, status int, body string) {
	w.Header().Set("Content-Type", "application/json")
	w.WriteHeader(status)
	io.WriteString(w, body)
}

func TestDoFillsThePathQueryBodyAndBearer(t *testing.T) {
	server, seen := serve(t, func(w http.ResponseWriter, r *http.Request, n int) {
		switch r.URL.Path {
		case "/openapi.json":
			answer(w, 200, `{"openapi":"3.1.0"}`)
		case "/api/org/wallets":
			answer(w, 200, `{"wallets":[],"next_cursor":null}`)
		default:
			answer(w, 201, `{"asset":"native"}`)
		}
	})
	client := NewClient(server.URL + "/").Use(Token("jwt"))
	ctx := context.Background()

	start := int64(7)
	index, err := WalletIndexesCreate(ctx, client, WalletIndexesCreateRequest{
		ID:                       "a b/c",
		CreateWalletIndexRequest: CreateWalletIndexRequest{Asset: "native", Start: &start},
	})
	if err != nil || index.Asset != "native" {
		t.Fatal(index, err)
	}
	limit, cursor := int64(5), "x&y"
	if _, err := WalletsList(ctx, client, WalletsListRequest{Limit: &limit, Cursor: &cursor}); err != nil {
		t.Fatal(err)
	}
	document, err := OpenapiGet(ctx, client, OpenapiGetRequest{})
	if err != nil || string(document.Value) != `{"openapi":"3.1.0"}` {
		t.Fatal(string(document.Value), err)
	}
	want := []string{
		`POST /api/org/wallets/a%20b%2Fc/indexes {"asset":"native","start":7}`,
		`GET /api/org/wallets?cursor=x%26y&limit=5`,
		`GET /openapi.json`,
	}
	if fmt.Sprint(seen.requests) != fmt.Sprint(want) {
		t.Errorf("sent %q\nwant %q", seen.requests, want)
	}
	for _, bearer := range seen.bearers {
		if bearer != "jwt" {
			t.Errorf("bearer %q", bearer)
		}
	}
}

func TestDoMapsTheErrorBody(t *testing.T) {
	server, _ := serve(t, func(w http.ResponseWriter, r *http.Request, n int) {
		if n == 1 {
			answer(w, 403, `{"kind":"permission_denied","message":"no","reason":"missing_scope","details":{"metadata":{"scope":"com.hashinbox.org.wallets:read"}}}`)
			return
		}
		answer(w, 503, `{"status":"down"}`)
	})
	client := NewClient(server.URL)
	_, err := WalletsList(context.Background(), client, WalletsListRequest{})
	var api *APIError
	if !errors.As(err, &api) || api.Status != 403 || api.Kind != KindPermissionDenied || api.Message != "no" ||
		api.Details.Metadata["scope"] != "com.hashinbox.org.wallets:read" || WrapError(err, KindUnknown).Reason != ReasonMissingScope {
		t.Fatalf("%#v", err)
	}
	_, err = WalletsList(context.Background(), client, WalletsListRequest{})
	if !errors.As(err, &api) || api.Status != 503 || api.Kind != KindUnavailable || api.Details.Metadata["response"] != `{"status":"down"}` {
		t.Fatalf("%#v", err)
	}
}

func TestStreamReadsEventsUntilCancelled(t *testing.T) {
	server, _ := serve(t, func(w http.ResponseWriter, r *http.Request, n int) {
		w.Header().Set("Content-Type", "text/event-stream")
		io.WriteString(w, ": hello\n\nevent: missed\ndata: {\"missed\":2}\n\ndata: a\ndata: b\nid: 7\n\n")
		w.(http.Flusher).Flush()
		select {
		case <-r.Context().Done():
		case <-time.After(10 * time.Second):
		}
	})
	client := NewClient(server.URL).Use(Token("jwt"))
	ctx, cancel := context.WithCancel(context.Background())
	defer cancel()
	stream, err := LogsStream(ctx, client, LogsStreamRequest{})
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Close()
	first, err := stream.Next()
	if err != nil || first != (RawEvent{Event: "missed", Data: `{"missed":2}`}) {
		t.Fatal(first, err)
	}
	second, err := stream.Next()
	if err != nil || second != (RawEvent{Event: "message", Data: "a\nb", ID: "7"}) {
		t.Fatal(second, err)
	}
	cancel()
	if _, err := stream.Next(); err == nil {
		t.Fatal("not cancelled")
	}
}

// windows is a stream server: answer n (1-based) as answers[n-1]
// (`503`/`401`: that status; else that body, then its end), recording each
// `cursor` query; past the last, open until the client leaves.
func windows(t *testing.T, answers ...string) (*HTTPClient, *[]string, *sync.Mutex) {
	var mu sync.Mutex
	var ids []string
	server, _ := serve(t, func(w http.ResponseWriter, r *http.Request, n int) {
		mu.Lock()
		ids = append(ids, r.URL.Query().Get("cursor"))
		mu.Unlock()
		if n > len(answers) {
			w.Header().Set("Content-Type", "text/event-stream")
			w.(http.Flusher).Flush()
			<-r.Context().Done()
			return
		}
		switch body := answers[n-1]; body {
		case "503", "401":
			status := map[string]int{"503": 503, "401": 401}[body]
			answer(w, status, `{"kind":"unavailable","message":"no","details":{}}`)
		default:
			w.Header().Set("Content-Type", "text/event-stream")
			io.WriteString(w, body)
		}
	})
	client := NewClient(server.URL, WithStreamBackoff(time.Millisecond, 4*time.Millisecond)).Use(Token("jwt"))
	return client, &ids, &mu
}

// readData is the data of the next n events of stream.
func readData(t *testing.T, stream *Stream[RawEvent], n int) []string {
	t.Helper()
	var data []string
	for range n {
		event, err := stream.Next()
		if err != nil {
			t.Fatal(data, err)
		}
		data = append(data, event.Data)
	}
	return data
}

func TestStreamReconnectsAfterEachWindowFromTheLastID(t *testing.T) {
	client, ids, mu := windows(t,
		"data: a\nid: 1\n\ndata: b\nid: 2\n\nevent: close\ndata: {}\n\n",
		"data: c\nid: 3\n\nevent: close\ndata: {}\n\n",
		"data: d\nid: 4\n\n",
	)
	own := "0"
	stream, err := LogsStream(context.Background(), client, LogsStreamRequest{Cursor: &own})
	if err != nil {
		t.Fatal(err)
	}
	defer stream.Stop()
	if got := strings.Join(readData(t, stream, 4), ""); got != "abcd" {
		t.Fatal(got)
	}
	if _, err := stream.Next(); err != io.EOF {
		t.Fatal("an answer without close ends it:", err)
	}
	mu.Lock()
	defer mu.Unlock()
	if strings.Join(*ids, ",") != "0,2,3" || stream.Cursor() != "4" {
		t.Fatal(*ids, stream.Cursor())
	}
}

func TestStreamStopsReconnecting(t *testing.T) {
	client, ids, mu := windows(t, "data: a\nid: 1\n\nevent: close\ndata: {}\n\n")
	stream, err := LogsStream(context.Background(), client, LogsStreamRequest{})
	if err != nil {
		t.Fatal(err)
	}
	readData(t, stream, 1)
	go func() {
		time.Sleep(50 * time.Millisecond)
		stream.Stop()
	}()
	if _, err := stream.Next(); err != io.EOF {
		t.Fatal(err)
	}
	time.Sleep(20 * time.Millisecond)
	mu.Lock()
	defer mu.Unlock()
	if len(*ids) != 2 {
		t.Fatal("reconnected after Stop:", *ids)
	}
}

func TestStreamBacksOffOnErrorsAndEndsOnARefusal(t *testing.T) {
	client, ids, mu := windows(t,
		"data: a\nid: 1\n\nevent: close\ndata: {}\n\n",
		"503", "503",
		"data: b\nid: 2\n\nevent: close\ndata: {}\n\n",
		"401",
	)
	stream, err := LogsStream(context.Background(), client, LogsStreamRequest{})
	if err != nil {
		t.Fatal(err)
	}
	started := time.Now()
	if got := strings.Join(readData(t, stream, 2), ""); got != "ab" {
		t.Fatal(got)
	}
	if waited := time.Since(started); waited < 3*time.Millisecond {
		t.Fatal("no backoff:", waited)
	}
	_, err = stream.Next()
	var refused *APIError
	if !errors.As(err, &refused) || refused.Status != 401 {
		t.Fatal(err)
	}
	if _, err := stream.Next(); err != io.EOF {
		t.Fatal(err)
	}
	mu.Lock()
	defer mu.Unlock()
	if strings.Join(*ids, ",") != ",1,1,1,2" {
		t.Fatal(*ids)
	}
}

func TestWrapError(t *testing.T) {
	api := &APIError{Status: 401, Kind: KindUnauthenticated, Reason: ReasonTOTPRequired}
	if WrapError(api, KindUnknown) != api || WrapError(fmt.Errorf("login: %w", api), KindUnknown) != api {
		t.Fatal("not as is")
	}
	transport := &url.Error{Op: "Get", URL: "http://x", Err: errors.New("refused")}
	if got := WrapError(transport, KindUnknown); got.Status != 0 || got.Kind != KindUnknown || got.Reason != "" ||
		got.Message != transport.Error() || !errors.Is(got, transport) {
		t.Fatalf("%#v", got)
	}
	if got := WrapError(transport, KindUnavailable); got.Kind != KindUnavailable {
		t.Fatalf("%#v", got)
	}
	if WrapError(nil, KindUnknown) != nil {
		t.Fatal("nil wrapped")
	}
}

func TestATimeoutACancelANetworkErrorEachItsKind(t *testing.T) {
	server, _ := serve(t, func(w http.ResponseWriter, r *http.Request, n int) {
		<-r.Context().Done()
	})
	_, err := VersionGet(context.Background(), NewClient(server.URL, WithTimeout(10*time.Millisecond)), VersionGetRequest{})
	if got := WrapError(err, KindUnknown); got.Kind != KindDeadlineExceeded {
		t.Fatalf("%#v", got)
	}
	cancelled, cancel := context.WithCancel(context.Background())
	cancel()
	_, err = VersionGet(cancelled, NewClient(server.URL), VersionGetRequest{})
	if got := WrapError(err, KindUnknown); got.Kind != KindCancelled {
		t.Fatalf("%#v", got)
	}
	_, err = VersionGet(context.Background(), NewClient("http://127.0.0.1:1"), VersionGetRequest{})
	if got := WrapError(err, KindUnknown); got.Kind != KindUnavailable || got.Status != 0 {
		t.Fatalf("%#v", got)
	}
}

// userSession is the vectors' user session.
func userSession(t *testing.T) Session {
	t.Helper()
	var v sessionVectors
	read(t, "session.json", &v)
	session, err := ParseSession(v.User.Token)
	if err != nil {
		t.Fatal(err)
	}
	return session
}

// unauthenticated is a 401 of reason.
func unauthenticated(reason string) string {
	return `{"kind":"unauthenticated","message":"` + reason + `","reason":"` + reason + `"}`
}

// answers is a test server answering call n (1-based) with handles[n-1].
func answers(t *testing.T, handles ...func(w http.ResponseWriter)) (*httptest.Server, *seen) {
	t.Helper()
	return serve(t, func(w http.ResponseWriter, r *http.Request, n int) {
		if n > len(handles) {
			t.Errorf("unexpected call %d %s", n, r.URL)
			w.WriteHeader(500)
			return
		}
		handles[n-1](w)
	})
}

// status answers status with body.
func status(code int, body string) func(w http.ResponseWriter) {
	return func(w http.ResponseWriter) { answer(w, code, body) }
}

// empty answers 204.
func empty(w http.ResponseWriter) {
	w.WriteHeader(204)
}

// sessions is a client with store's middleware: TOTP, SessionAuth, Renew.
func sessions(url string, store *SessionStore) *HTTPClient {
	return NewClient(url).Use(TOTP(store), SessionAuth(store), Renew(store))
}

func TestAny401ForTheSessionSentDropsIt(t *testing.T) {
	user := userSession(t)
	server, seen := answers(t,
		status(404, `{"kind":"not_found","message":"no such wallet"}`),
		status(401, unauthenticated(ReasonWrongCredentials)),
		status(401, unauthenticated(ReasonSessionExpired)),
	)
	store := &SessionStore{}
	store.SetSession(&user)
	var changes []*Session
	store.OnSession = func(session *Session) { changes = append(changes, session) }
	client := sessions(server.URL, store)
	ctx := context.Background()
	_, err := WalletGet(ctx, client, WalletGetRequest{ID: "a.b.c"})
	var api *APIError
	if !errors.As(err, &api) || api.Status != 404 || api.Kind != KindNotFound || api.Message != "no such wallet" {
		t.Fatalf("%#v", err)
	}
	if _, ok := store.Session(); !ok {
		t.Fatal("dropped on a 404")
	}
	if _, err := WalletGet(ctx, client, WalletGetRequest{ID: "a.b.c"}); WrapError(err, KindUnknown).Reason != ReasonWrongCredentials {
		t.Fatal(err)
	}
	if _, ok := store.Session(); ok {
		t.Fatal("kept after a 401")
	}
	if _, err := WalletGet(ctx, client, WalletGetRequest{ID: "a.b.c"}); WrapError(err, KindUnknown).Reason != ReasonSessionExpired {
		t.Fatal(err)
	}
	if seen.bearers[2] != "" || len(changes) != 1 || changes[0] != nil {
		t.Fatal(seen.bearers, changes)
	}
}

func TestLoginSendsNoBearerAndKeepsTheSession(t *testing.T) {
	user := userSession(t)
	issued := `{"token":"` + user.Token + `","expires_at":1,"scopes":{}}`
	server, seen := answers(t, status(401, unauthenticated(ReasonTOTPRequired)), status(200, issued), empty)
	store := &SessionStore{}
	store.SetSession(&user)
	client := sessions(server.URL, store)
	ctx := context.Background()
	email, password := "a@b", "p"
	login := SessionCreateRequest{CreateSessionRequest{Email: &email, Password: &password}}
	if _, err := SessionCreate(ctx, client, login); WrapError(err, KindUnknown).Reason != ReasonTOTPRequired {
		t.Fatal(err)
	}
	if _, ok := store.Session(); !ok {
		t.Fatal("a login's 401 dropped the session")
	}
	created, err := SessionCreate(ctx, client, login)
	if err != nil {
		t.Fatal(err)
	}
	session, err := ParseSession(created.Token)
	if err != nil {
		t.Fatal(err)
	}
	store.SetSession(&session)
	all := true
	if _, err := SessionDelete(ctx, client, SessionDeleteRequest{All: &all}); err != nil {
		t.Fatal(err)
	}
	want := []string{
		`POST /api/session {"email":"a@b","password":"p"}`,
		`POST /api/session {"email":"a@b","password":"p"}`,
		`DELETE /api/session?all=true`,
	}
	if fmt.Sprint(seen.requests) != fmt.Sprint(want) || seen.bearers[0] != "" || seen.bearers[1] != "" ||
		seen.bearers[2] != user.Token {
		t.Fatal(seen.requests, seen.bearers)
	}
}

func TestAnAnswersXSessionBecomesTheStoresSession(t *testing.T) {
	var v sessionVectors
	read(t, "session.json", &v)
	renewed := v.Sessions[0].Token
	user := userSession(t)
	server, seen := answers(t,
		func(w http.ResponseWriter) {
			w.Header().Set(HeaderSession, renewed)
			answer(w, 200, `{}`)
		},
		status(200, `{}`),
	)
	store := &SessionStore{}
	store.SetSession(&user)
	var changes []string
	store.OnSession = func(session *Session) { changes = append(changes, session.Token) }
	client := sessions(server.URL, store)
	for range 2 {
		if _, err := WalletGet(context.Background(), client, WalletGetRequest{ID: "a.b.c"}); err != nil {
			t.Fatal(err)
		}
	}
	if current, _ := store.Session(); current.Token != renewed || fmt.Sprint(changes) != fmt.Sprint([]string{renewed}) ||
		seen.bearers[1] != renewed {
		t.Fatal(current.Token, changes, seen.bearers)
	}
}

func TestTOTPRequiredAsksTheStoreAndRetriesAWrongCodeAsksAgain(t *testing.T) {
	user := userSession(t)
	server, seen := answers(t,
		status(401, unauthenticated(ReasonTOTPRequired)),
		status(401, unauthenticated(ReasonWrongCredentials)),
		empty,
	)
	var asked []string
	codes := []string{"111111", "222222"}
	store := &SessionStore{TOTP: func(_ context.Context, _ *Sent, err *APIError) (string, bool) {
		asked = append(asked, err.Reason)
		code := codes[0]
		codes = codes[1:]
		return code, true
	}}
	store.SetSession(&user)
	if _, err := TwoFactorStop(context.Background(), sessions(server.URL, store), TwoFactorStopRequest{}); err != nil {
		t.Fatal(err)
	}
	if fmt.Sprint(asked) != fmt.Sprint([]string{ReasonTOTPRequired, ReasonWrongCredentials}) {
		t.Fatal(asked)
	}
	if fmt.Sprint(seen.totps) != fmt.Sprint([]string{"", "111111", "222222"}) ||
		fmt.Sprint(seen.bearers) != fmt.Sprint([]string{user.Token, user.Token, user.Token}) {
		t.Fatal(seen.totps, seen.bearers)
	}
	if current, ok := store.Session(); !ok || current.Token != user.Token {
		t.Fatal("the session was dropped")
	}
}

func TestACancelledCodeReturnsThe401AndKeepsTheSession(t *testing.T) {
	user := userSession(t)
	server, seen := answers(t,
		status(401, unauthenticated(ReasonTOTPRequired)),
		status(401, unauthenticated(ReasonWrongCredentials)),
	)
	asked := 0
	store := &SessionStore{TOTP: func(context.Context, *Sent, *APIError) (string, bool) {
		asked++
		return "111111", asked == 1
	}}
	store.SetSession(&user)
	_, err := TwoFactorStop(context.Background(), sessions(server.URL, store), TwoFactorStopRequest{})
	if got := WrapError(err, KindUnknown); got.Status != 401 || got.Reason != ReasonWrongCredentials {
		t.Fatalf("%#v", err)
	}
	if len(seen.requests) != 2 {
		t.Fatal(seen.requests)
	}
	if _, ok := store.Session(); !ok {
		t.Fatal("the session was dropped")
	}
}

func TestALoginsTOTPRequiredAsksTooItsWrongPasswordJustReturns(t *testing.T) {
	user := userSession(t)
	issued := `{"token":"` + user.Token + `","expires_at":1,"scopes":{}}`
	server, seen := answers(t,
		status(401, unauthenticated(ReasonTOTPRequired)),
		status(200, issued),
		status(401, unauthenticated(ReasonWrongCredentials)),
	)
	asked := 0
	store := &SessionStore{TOTP: func(context.Context, *Sent, *APIError) (string, bool) {
		asked++
		return "123456", true
	}}
	client := sessions(server.URL, store)
	email, password := "a@b", "p"
	login := SessionCreateRequest{CreateSessionRequest{Email: &email, Password: &password}}
	created, err := SessionCreate(context.Background(), client, login)
	if err != nil || created.Token != user.Token {
		t.Fatal(created, err)
	}
	if fmt.Sprint(seen.bearers[:2]) != "[ ]" || fmt.Sprint(seen.totps[:2]) != "[ 123456]" ||
		seen.requests[1] != `POST /api/session {"email":"a@b","password":"p"}` {
		t.Fatal(seen.bearers, seen.totps, seen.requests)
	}
	if _, err := SessionCreate(context.Background(), client, login); WrapError(err, KindUnknown).Reason != ReasonWrongCredentials {
		t.Fatal(err)
	}
	if asked != 1 {
		t.Fatal("asked", asked)
	}
}

func TestACallReturnsOnlyAfterEveryHookOfEveryAttempt(t *testing.T) {
	server, seen := answers(t, status(200, `{"version":"1"}`), status(200, `{"version":"2"}`))
	var done []string
	client := NewClient(server.URL).Use(
		Middleware{After: func(ctx context.Context, sent *Sent, _ *http.Response, retry Retry) (*http.Response, error) {
			if sent.Header.Get("X-Again") != "" {
				return nil, nil
			}
			sent.Header.Set("X-Again", "1")
			again, err := retry(ctx, sent)
			if err == nil {
				again.Body.Close()
			}
			return nil, err
		}},
		Middleware{After: func(_ context.Context, _ *Sent, response *http.Response, _ Retry) (*http.Response, error) {
			var got VersionGetResponse
			if err := json.NewDecoder(response.Body).Decode(&got); err != nil {
				return nil, err
			}
			response.Body = io.NopCloser(strings.NewReader(`{"version":"` + got.Version.Version + `"}`))
			time.Sleep(5 * time.Millisecond)
			done = append(done, got.Version.Version)
			return nil, nil
		}},
	)
	got, err := VersionGet(context.Background(), client, VersionGetRequest{})
	if err != nil || got.Version.Version != "1" {
		t.Fatal(got, err)
	}
	if len(seen.requests) != 2 || fmt.Sprint(done) != "[2 1]" {
		t.Fatal(seen.requests, done)
	}
}
