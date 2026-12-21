//! Users (design 096), what `/v1/users`, `/v1/user` and the bootstrap
//! share: a user asked for, built (its password hashed) and kept (the root
//! only while no user exists), whether the root exists (cached once true),
//! a password saved and a two-factor code used.

use std::sync::atomic::{AtomicBool, Ordering};

use crypto::password;
use dsql::Conn;
use scope::Scopes;

use error::{Context as _, Error, Kind, ResultExt as _, Wrap as _, bail, ensure};

use super::{
    now,
    sessions::{Packed, reason},
};
use crate::{
    auth,
    db::Db,
    models::{Session, User, User2fa, organization::OrgId, user, user_2fa},
};

/// A user asked for: `POST /v1/users`.
pub(crate) struct NewUser {
    pub(crate) email: String,
    pub(crate) name: String,
    /// `None`: no dashboard login.
    pub(crate) password: Option<String>,
    /// Packed; none when `None` (the root: every scope).
    pub(crate) scopes: Option<Packed>,
}

impl NewUser {
    /// The user asked for, its email and name trimmed, unchecked
    /// ([`NewUser::validate`]).
    pub(crate) fn new(
        email: &str,
        name: &str,
        password: Option<String>,
        scopes: Option<Packed>,
    ) -> Self {
        Self {
            email: email.trim().to_owned(),
            name: name.trim().to_owned(),
            password,
            scopes,
        }
    }

    /// Checks it, reading nothing: an email with `@`, a name, a password
    /// of 8 characters at least, scopes this server knows.
    ///
    /// # Errors
    ///
    /// [`Error::invalid_argument`], naming the field.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        ensure!(
            (3..=254).contains(&self.email.len()) && self.email.contains('@'),
            InvalidArgument,
            field = "email",
            "not an email"
        );
        user::check_name(&self.name)?;
        if let Some(password) = &self.password {
            user::check_password(password)?;
        }
        if let Some(scopes) = &self.scopes {
            auth::unpacked(scopes)?;
        }
        Ok(())
    }
}

/// `password`'s argon2id hash, on a blocking thread; the caller checks
/// it first ([`user::check_password`]).
pub(crate) async fn hashed(password: String) -> Result<String, Error> {
    let hashed = tokio::task::spawn_blocking(move || password::hash(&password)).await;
    hashed
        .wrap(Kind::Unavailable)
        .context("the password hash did not finish")?
}

/// The user of organization `org` `new` asks for, holding `scopes` there,
/// its password hashed.
///
/// # Errors
///
/// The hash.
pub(crate) async fn user_of(new: NewUser, scopes: Scopes, org: OrgId) -> Result<User, Error> {
    let hash = match new.password {
        Some(password) => Some(hashed(password).await?),
        None => None,
    };
    User::new(org, new.email, new.name, hash, scopes, now())
}

/// Keeps `user` on `conn` (in the caller's write): the person, then it in
/// its organization. Already exists when it is the `root` and its
/// organization has a user first, or when the email is taken, in any
/// organization: a person who exists is put in no organization here.
///
/// # Errors
///
/// [`error::Kind::AlreadyExists`] when the root exists or the email is
/// taken; the store.
pub(crate) async fn insert(conn: &mut Conn, user: &User, root: bool) -> error::Result<()> {
    if root && user::db::any(conn, &user.org_id).await? {
        bail!(AlreadyExists, "the root user exists already");
    }
    match user::db::insert(conn, user).await {
        Err(diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            _,
        )) => bail!(AlreadyExists, "the email is taken"),
        kept => kept?,
    }
    user::db::insert_member(conn, user).await?;
    Ok(())
}

/// The root user of organization `org` `new` asks for: every scope, its
/// password hashed; kept by [`insert`].
///
/// # Errors
///
/// The hash; no randomness.
pub(crate) async fn root_of(new: NewUser, org: OrgId) -> Result<User, Error> {
    user_of(new, auth::everything(), org).await
}

/// Whether the default organization has a user: `root_exists` once true,
/// else read (one `EXISTS`) and kept in it when true.
///
/// # Errors
///
/// The store.
pub(crate) async fn root_exists(conn: &mut Conn, root_exists: &AtomicBool) -> Result<bool, Error> {
    if root_exists.load(Ordering::Relaxed) {
        return Ok(true);
    }
    let exists = user::db::any(conn, &OrgId::default_org()).await?;
    if exists {
        root_exists.store(true, Ordering::Relaxed);
    }
    Ok(exists)
}

/// Uses `code` of `user`'s two-factor, turning it on if it was not.
///
/// # Errors
///
/// Unauthenticated, `wrong_credentials`, when the code is wrong or replayed; not found when no
/// two-factor was started; the store.
pub(crate) async fn use_code(conn: &mut Conn, user: &User, code: String) -> Result<User2fa, Error> {
    let (id, at) = (&user.id, now());
    let Some(row) = user_2fa::db::get(conn, id).await.optional()? else {
        bail!(NotFound, "two-factor was not started");
    };
    let used = match row.step_of(&code, at) {
        Some(step) => user_2fa::db::use_step(conn, &row, step, at).await?,
        None => 0,
    };
    ensure!(
        used > 0,
        Unauthenticated,
        reason = reason::WRONG_CREDENTIALS,
        "the code is wrong, or used already"
    );
    Ok(row)
}

/// Writes `hash` and invalidates every organization's sessions of `session`'s
/// user in one transaction, returning the invalidation timestamp (Unix ms).
/// Re-checks the user's membership and secret inside the transaction so a
/// user disabled, removed, recreated or logged out while hashing cannot
/// change the shared password or end another organization's sessions.
///
/// # Errors
///
/// Unauthenticated, `session_expired`, when the session is no longer
/// accepted; the store.
pub(crate) async fn save_password(db: &Db, session: &Session, hash: &str) -> Result<i64, Error> {
    let user = &session.user;
    dsql::with_conn(db, async |c| {
        dsql::begin(c, async |tx| {
            let current = user::db::get(tx, &user.org_id, &user.id).await.optional()?;
            let still_ok = current.is_some_and(|current| {
                current.session_secret == user.session_secret
                    && current.accepts(&session.claims, None)
            });
            ensure!(
                still_ok,
                Unauthenticated,
                reason = reason::SESSION_EXPIRED,
                "the session expired or was ended: log in again"
            );
            let at = now();
            user::db::update_password_hash(tx, &user.id, hash).await?;
            user::db::invalidate_all(tx, &user.id, at).await?;
            Ok::<_, Error>(at)
        })
        .await
    })
    .await
}
