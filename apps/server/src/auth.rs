//! Who may call, without a table or HTTP (design 096): the scope schema
//! ([`HASHINBOX`]). A key's id and secret are `models::user_key`'s. Password hashes,
//! TOTP codes and the recovery words are `crypto`'s; a session's JWT is
//! `models::session`'s. The tables are the `user`, `user_key` and
//! `user_2fa` models; the checks run in `api::middleware`.

use error::{Context as _, Error, ResultExt as _, bail};
use scope::{Packed, Scopes};

scope::schema! {
    /// Every scope the server checks, a tree named after the routes' URL:
    /// `org.wallets` for `/api/org/wallets`, `markets` for `/api/markets`.
    /// A sub-resource sits under its parent (`org.networks.endpoints`), and
    /// a scope covers its whole subtree: `org` is everything in an
    /// organization, and what a user there or a key may hold; the rest is
    /// above organizations, held on the user. A wallet's own routes are `org.wallets[id]` and below.
    /// Assets and market prices need only a session.
    pub(crate) static HASHINBOX = com.hashinbox {
        org,
        org.wallets,
        org.wallets.indexes,
        org.wallets.tags,
        org.wallets.transactions,
        org.networks,
        org.networks.endpoints,
        org.networks.routes,
        org.networks.transactions,
        org.triggers,
        org.triggers.runs,
        org.jobs,
        org.logs,
        org.stats,
        org.users,
        org.keys,
        org.settings,
        jobs,
        logs,
        stats,
        markets,
        networks,
        networks.endpoints,
        networks.routes,
        users,
    }
}

/// What holding a scope needs beyond its subtree: source → targets
/// (`Scopes::expand`). A target takes the held scope's level (`:read`
/// stays read) unless written `:read`. Published in the OpenAPI document
/// as `x-hashinbox-depends`, so the clients' `can` expands the same.
pub(crate) const DEPENDS: &[(&str, &[&str])] = &[
    // A trigger's send broadcasts from the wallets its selector picks.
    ("com.hashinbox.org.triggers", &["com.hashinbox.org.wallets"]),
    // A send is followed as its broadcast job.
    ("com.hashinbox.org.wallets", &["com.hashinbox.org.jobs"]),
    // Nodes are added to, and their transactions browsed by, a network:
    // each needs the networks seen.
    (
        "com.hashinbox.org.networks.endpoints",
        &["com.hashinbox.org.networks:read"],
    ),
    (
        "com.hashinbox.org.networks.transactions",
        &["com.hashinbox.org.networks:read"],
    ),
    // A route picks among the network's nodes.
    (
        "com.hashinbox.org.networks.routes",
        &["com.hashinbox.org.networks.endpoints:read"],
    ),
    // Server nodes & routes need the server networks list.
    (
        "com.hashinbox.networks.endpoints",
        &["com.hashinbox.networks:read"],
    ),
    (
        "com.hashinbox.networks.routes",
        &["com.hashinbox.networks.endpoints:read"],
    ),
];

/// Checks [`HASHINBOX`] knows each of `scopes` (a typo is not known).
///
/// # Errors
///
/// Invalid argument, field `scopes`, naming the first one it does not know.
pub(crate) fn known(scopes: &Scopes) -> Result<(), Error> {
    if let Some(unknown) = scopes.iter().find(|scope| !HASHINBOX.knows(scope)) {
        bail!(
            InvalidArgument,
            field = "scopes",
            "{unknown} is not a known scope"
        );
    }
    Ok(())
}

/// Checks `within` (an issuer's scopes) covers `scopes`, each expanded.
///
/// # Errors
///
/// Permission denied, naming the first one wider than `within`.
pub(crate) fn covered(within: &Scopes, scopes: &Scopes) -> Result<(), Error> {
    if let Some(wider) = expanded(within).first_uncovered(&expanded(scopes)) {
        bail!(
            PermissionDenied,
            "{wider} is wider than the issuer's scopes"
        );
    }
    Ok(())
}

/// `packed` as scopes the schema knows, covered by `within` (the
/// issuer's), each expanded: what a session, key or user may be issued.
///
/// # Errors
///
/// Invalid argument when one does not parse or is unknown; permission denied when one is
/// wider than `within`.
pub(crate) fn narrowed(packed: &Packed, within: &Scopes) -> Result<Scopes, Error> {
    let scopes = unpacked(packed)?;
    covered(within, &scopes)?;
    Ok(scopes.compress())
}

/// `packed` as scopes the schema knows, reading nothing: the shape a
/// request's `scopes` is validated by.
///
/// # Errors
///
/// Invalid argument, field `scopes`, when one does not parse or is unknown.
pub(crate) fn unpacked(packed: &Packed) -> Result<Scopes, Error> {
    let scopes = Scopes::unpack(packed)
        .context("a scope does not parse")
        .field("scopes", "does not parse")?;
    known(&scopes)?;
    Ok(scopes)
}

/// `scopes` and what they need ([`DEPENDS`]): what a session may do.
pub(crate) fn expanded(scopes: &Scopes) -> Scopes {
    scopes.expand(DEPENDS)
}

/// [`unpacked`], each in an organization: what a user there or a key may be
/// given.
///
/// # Errors
///
/// As [`unpacked`]; invalid argument, field `scopes`, for one wider than
/// `com.hashinbox.org`.
pub(crate) fn unpacked_org(packed: &Packed) -> Result<Scopes, Error> {
    let scopes = unpacked(packed)?;
    if let Some(wider) = organization().first_uncovered(&scopes) {
        bail!(
            InvalidArgument,
            field = "scopes",
            "{wider} is not com.hashinbox.org or below"
        );
    }
    Ok(scopes)
}

/// Everything in an organization: what its owner holds there.
pub(crate) fn organization() -> Scopes {
    "com.hashinbox.org".parse().unwrap_or_default()
}

/// Every scope: what the first user holds everywhere.
pub(crate) fn everything() -> Scopes {
    "com.hashinbox".parse().unwrap_or_default()
}
