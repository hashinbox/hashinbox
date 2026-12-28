// A Node backend holding a key: it creates a customer's wallet, then hands
// the customer's browser a 15-minute token that reads only that wallet. The
// secret never leaves this process; it signs the backend's own sessions too.
// The machine's clock must be roughly right (the server takes an `iat` at
// most 60 s ahead).
import {
  session,
  HttpClient,
  Secret,
  SessionStore,
  walletsCreate,
} from "../src/index";

const secret = Secret.parse(
  process.env.HASHINBOX_KEY_ID ?? "",
  process.env.HASHINBOX_KEY_SECRET ?? "",
);
const store = new SessionStore();
const api = new HttpClient(process.env.HASHINBOX_URL).use(session(store));

/** A new deposit wallet for `customer`, and the token its page uses. */
export async function depositFor(customer: string) {
  // The backend's own session (covered by the key's scopes), signed anew before it ends.
  const kept = store.session;
  if (!kept || kept.expiresAt - Date.now() / 1000 < 60)
    store.session = await secret.issue({
      scopes: "com.hashinbox.org.wallets",
      ttl: 3600,
    });
  const wallet = await walletsCreate(api, {
    body: { chain: "ethereum", network: "mainnet", external_id: customer },
  });
  const session = await secret.issue({
    scopes: `com.hashinbox.org.wallets[${wallet.id}]:read`,
    subject: customer,
    ttl: 15 * 60,
  });
  return {
    wallet: wallet.id,
    token: session.token,
    expiresAt: session.expiresAt,
  };
}
