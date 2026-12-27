//! Users (design 096), what `/api/org/users`, `/api/user` and the bootstrap
//! share: a user asked for, built (its password hashed) and kept, a user
//! of an organization (the root only while no user exists), whether the root
//! exists (cached once true), a new password or recovery passphrase saved
//! and a two-factor code used.

use std::sync::atomic::{AtomicBool, Ordering};

use crypto::{mnemonic::Mnemonic, password};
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
    models::{
        OrganizationUser, Session, User, User2fa, organization::OrgId, organization_user, user,
        user_2fa,
    },
};

/// A user asked for: `POST /api/org/users`.
pub(crate) struct NewUser {
    pub(crate) email: String,
    pub(crate) name: String,
    /// `None`: no dashboard login.
    pub(crate) password: Option<String>,
    /// Its recovery passphrase, 12 BIP39 words; `None`: none.
    pub(crate) recovery: Option<String>,
    /// What it may do in the organization, packed; nothing when `None`.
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
            recovery: None,
            scopes,
        }
    }

    /// Checks it, reading nothing: an email with `@`, a name, a password
    /// of 8 characters at least, 12 recovery words, scopes of an
    /// organization.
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
        if let Some(words) = &self.recovery {
            check_words("recovery_passphrase", words)?;
        }
        if let Some(scopes) = &self.scopes {
            auth::unpacked_org(scopes)?;
        }
        Ok(())
    }
}

/// Checks `words`, sent as `field`: 12 BIP39 words, any case and spacing.
///
/// # Errors
///
/// [`Error::invalid_argument`], naming the field.
pub(crate) fn check_words(field: &str, words: &str) -> Result<(), Error> {
    ensure!(
        Mnemonic::parse(words).is_ok(),
        InvalidArgument,
        field = field,
        "{field} must be 12 BIP39 words"
    );
    Ok(())
}

/// `password`'s argon2id hash, on a blocking thread; the caller checks
/// it first ([`user::check_password`]).
pub(crate) async fn hashed(password: String) -> Result<String, Error> {
    let hashed = tokio::task::spawn_blocking(move || password::hash(&password)).await;
    hashed
        .wrap(Kind::Unavailable)
        .context("the password hash did not finish")?
}

/// `words`' argon2id hash in their normal form, what a login checks; the
/// caller checks them first ([`check_words`]).
pub(crate) async fn hashed_words(words: &str) -> Result<String, Error> {
    let words = Mnemonic::parse(words).wrap(Kind::InvalidArgument)?;
    hashed(words.to_string()).await
}

/// The user `new` asks for, holding `scopes` everywhere, its password and
/// words hashed; kept by [`insert`].
///
/// # Errors
///
/// The hashes; no randomness.
pub(crate) async fn user_of(new: NewUser, scopes: Scopes) -> Result<User, Error> {
    let password = match new.password {
        Some(password) => Some(hashed(password).await?),
        None => None,
    };
    let recovery = match new.recovery {
        Some(words) => Some(hashed_words(&words).await?),
        None => None,
    };
    User::new(new.email, new.name, password, recovery, scopes, now())
}

/// Keeps the new `user` on `conn` (in the caller's write) as a user of
/// `org` with `scopes` there. Already exists when the email is taken: a
/// person who exists is put in no organization here.
///
/// # Errors
///
/// [`error::Kind::AlreadyExists`] when the email is taken; the store.
pub(crate) async fn insert(
    conn: &mut Conn,
    user: &User,
    org: OrgId,
    scopes: Scopes,
) -> error::Result<OrganizationUser> {
    match user::db::insert(conn, user).await {
        Err(diesel::result::Error::DatabaseError(
            diesel::result::DatabaseErrorKind::UniqueViolation,
            _,
        )) => bail!(AlreadyExists, "the email is taken"),
        kept => kept?,
    }
    let added = OrganizationUser {
        org_id: org,
        user_id: user.id.clone(),
        scopes,
        disabled_at: None,
        created_at: user.created_at,
    };
    organization_user::db::insert(conn, &added).await?;
    Ok(added)
}

/// Keeps `root`, the first user ([`user_of`] with every scope), as the owner
/// of `org`, on `conn` (in the caller's write).
///
/// # Errors
///
/// [`error::Kind::AlreadyExists`] when there is a user already; the store.
pub(crate) async fn insert_root(
    conn: &mut Conn,
    root: &User,
    org: OrgId,
) -> error::Result<OrganizationUser> {
    if user::db::any(conn).await? {
        bail!(AlreadyExists, "the root user exists already");
    }
    insert(conn, root, org, auth::organization()).await
}

/// Whether there is a user: `root_exists` once true, else read (one
/// `EXISTS`) and kept in it when true.
///
/// # Errors
///
/// The store.
pub(crate) async fn root_exists(conn: &mut Conn, root_exists: &AtomicBool) -> Result<bool, Error> {
    if root_exists.load(Ordering::Relaxed) {
        return Ok(true);
    }
    let exists = user::db::any(conn).await?;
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

/// What a user signs in with, changed: each the new hash.
pub(crate) enum Change<'a> {
    /// A new password.
    Password(&'a str),
    /// New recovery words, or none.
    Recovery(Option<&'a str>),
}

/// Writes `change` of `session`'s user and, unless it only removes the
/// words, ends every session of theirs, in one transaction: when (Unix ms).
/// Read again inside it, so a user disabled or logged out while hashing
/// changes nothing.
///
/// # Errors
///
/// Unauthenticated, `session_expired`, when the session is no longer
/// accepted; the store.
pub(crate) async fn save(db: &Db, session: &Session, change: Change<'_>) -> Result<i64, Error> {
    let id = &session.user.id;
    dsql::with_conn(db, async |c| {
        dsql::begin(c, async |tx| {
            let current = user::db::get(tx, id).await.optional()?;
            ensure!(
                current.is_some_and(|current| current.accepts(&session.claims)),
                Unauthenticated,
                reason = reason::SESSION_EXPIRED,
                "the session expired or was ended: log in again"
            );
            match change {
                Change::Password(hash) => user::db::update_password_hash(tx, id, hash).await?,
                Change::Recovery(hash) => user::db::update_recovery_hash(tx, id, hash).await?,
            };
            let at = now();
            if !matches!(change, Change::Recovery(None)) {
                user::db::invalidate(tx, id, at).await?;
            }
            Ok::<_, Error>(at)
        })
        .await
    })
    .await
}
