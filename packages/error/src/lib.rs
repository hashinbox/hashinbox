//! One error for every layer, after gRPC's `google.rpc.Status`: a [`Kind`]
//! (gRPC's status codes), a message for people, a fixed machine
//! [`reason`](Error::reason) a client acts on, [`Details`] (the fields that
//! failed their check, string metadata), and the error that caused it.
//!
//! The cause is kept, never sent: [`std::error::Error::source`] walks it,
//! `{:#}` prints it after the message. The JSON body is
//! `{kind, message, reason?, details?: {fields?, metadata?}}`; it parses back
//! the same.
//!
//! Each layer keeps its own small error type and implements [`Classify`] on
//! it: `?` then turns it into an [`Error`], the layer's error kept whole as
//! the cause. [`is`] and [`find`] look for it again anywhere in a cause
//! chain, as Go's `errors.Is` and `errors.As` do; [`Context`] adds what was
//! being done, keeping the kind.
//!
//! Features map other layers into it: `diesel` (database errors by kind),
//! `axum` (an HTTP response; a body or query that does not parse), `utoipa`
//! (the body's schema).

use std::{borrow::Cow, collections::BTreeMap, fmt};

use serde::{Deserialize, Serialize};

#[cfg(feature = "axum")]
mod axum;
#[cfg(feature = "diesel")]
mod diesel;

/// What kind of failure an [`Error`] is: gRPC's status codes but `OK`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
#[serde(rename_all = "snake_case")]
pub enum Kind {
    /// The caller gave up (499).
    Cancelled,
    /// A failure nothing better describes (500).
    Unknown,
    /// Malformed input: a value failing its check (400).
    InvalidArgument,
    /// The work did not finish in time (504).
    DeadlineExceeded,
    /// What the input names is not kept (404).
    NotFound,
    /// What the input would create is kept already (409).
    AlreadyExists,
    /// Who is calling is known, but may not (403).
    PermissionDenied,
    /// A quota or rate limit is used up (429).
    ResourceExhausted,
    /// Well formed, but the current state refuses it (422).
    FailedPrecondition,
    /// A concurrent change won; trying again may work (409).
    Aborted,
    /// A value past its valid range (400).
    OutOfRange,
    /// Not done here (501).
    Unimplemented,
    /// This side failed: a bug, a broken invariant (500).
    Internal,
    /// A dependency is down or busy; trying again later may work (503).
    Unavailable,
    /// Data is lost or corrupt (500).
    DataLoss,
    /// Who is calling is not known (401).
    Unauthenticated,
}

impl Kind {
    /// Its name on the wire, as serde writes it: `not_found`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Cancelled => "cancelled",
            Self::Unknown => "unknown",
            Self::InvalidArgument => "invalid_argument",
            Self::DeadlineExceeded => "deadline_exceeded",
            Self::NotFound => "not_found",
            Self::AlreadyExists => "already_exists",
            Self::PermissionDenied => "permission_denied",
            Self::ResourceExhausted => "resource_exhausted",
            Self::FailedPrecondition => "failed_precondition",
            Self::Aborted => "aborted",
            Self::OutOfRange => "out_of_range",
            Self::Unimplemented => "unimplemented",
            Self::Internal => "internal",
            Self::Unavailable => "unavailable",
            Self::DataLoss => "data_loss",
            Self::Unauthenticated => "unauthenticated",
        }
    }

    /// Its HTTP status code.
    #[must_use]
    pub const fn http_status(self) -> u16 {
        match self {
            Self::Cancelled => 499,
            Self::Unknown | Self::Internal | Self::DataLoss => 500,
            Self::InvalidArgument | Self::OutOfRange => 400,
            Self::DeadlineExceeded => 504,
            Self::NotFound => 404,
            Self::AlreadyExists | Self::Aborted => 409,
            Self::PermissionDenied => 403,
            Self::ResourceExhausted => 429,
            Self::FailedPrecondition => 422,
            Self::Unimplemented => 501,
            Self::Unavailable => 503,
            Self::Unauthenticated => 401,
        }
    }
}

/// Its name on the wire ([`Kind::as_str`]).
impl fmt::Display for Kind {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter.write_str(self.as_str())
    }
}

/// One input field that failed its check.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct Field {
    /// The field's path in the input: `email`, `outputs.0.amount`.
    pub field: String,
    /// What is wrong with it, for people.
    pub message: String,
}

/// What a client needs past the reason: the fields that failed their check
/// and string metadata (`{"scope": "…"}`). Each part is absent when empty.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct Details {
    /// The input fields that failed their check.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub fields: Vec<Field>,
    /// Metadata of the reason, as strings.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub metadata: BTreeMap<String, String>,
}

impl Details {
    /// Whether it holds nothing.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.fields.is_empty() && self.metadata.is_empty()
    }
}

/// The error that caused an [`Error`].
type Source = Box<dyn std::error::Error + Send + Sync + 'static>;

/// A failure: its kind, its message, what a client acts on, and its cause.
#[derive(Serialize, Deserialize)]
#[cfg_attr(feature = "utoipa", derive(utoipa::ToSchema))]
pub struct Error {
    /// What kind of failure.
    pub kind: Kind,
    /// What went wrong, for people.
    pub message: String,
    /// A fixed machine string a client acts on: `totp_required`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    #[cfg_attr(feature = "utoipa", schema(value_type = Option<String>, nullable = false))]
    pub reason: Option<Cow<'static, str>>,
    /// The fields that failed and the reason's metadata.
    #[serde(default, skip_serializing_if = "Details::is_empty")]
    pub details: Details,
    /// The error that caused it: kept for logs, never sent.
    #[serde(skip)]
    source: Option<Source>,
}

impl Error {
    /// A failure of `kind` saying `message`.
    pub fn new(kind: Kind, message: impl Into<String>) -> Self {
        Self {
            kind,
            message: message.into(),
            reason: None,
            details: Details::default(),
            source: None,
        }
    }

    /// A failure of `kind` caused by `source`, saying what `source` and each
    /// of its causes say, each once.
    pub fn wrap(kind: Kind, source: impl Into<Source>) -> Self {
        let source = source.into();
        let mut message = String::new();
        for cause in chain(source.as_ref()) {
            let said = cause.to_string();
            if message.contains(&said) {
                continue;
            }
            if !message.is_empty() {
                message.push_str(": ");
            }
            message.push_str(&said);
        }
        Self::new(kind, message).caused_by(source)
    }

    /// The same, of kind `kind`.
    #[must_use]
    pub const fn with_kind(mut self, kind: Kind) -> Self {
        self.kind = kind;
        self
    }

    #[doc(hidden)]
    pub fn __bail(
        kind: Kind,
        message: String,
        reason: Option<&'static str>,
        field: Option<String>,
    ) -> Self {
        let mut error = match field {
            Some(field) => Self::new(kind, format!("{field}: {message}")).field(field, message),
            None => Self::new(kind, message),
        };
        if let Some(reason) = reason {
            error = error.with_reason(reason);
        }
        error
    }

    /// The caller gave up.
    pub fn cancelled(message: impl Into<String>) -> Self {
        Self::new(Kind::Cancelled, message)
    }

    /// A failure nothing better describes.
    pub fn unknown(message: impl Into<String>) -> Self {
        Self::new(Kind::Unknown, message)
    }

    /// Malformed input.
    pub fn invalid_argument(message: impl Into<String>) -> Self {
        Self::new(Kind::InvalidArgument, message)
    }

    /// The work did not finish in time.
    pub fn deadline_exceeded(message: impl Into<String>) -> Self {
        Self::new(Kind::DeadlineExceeded, message)
    }

    /// What the input names is not kept.
    pub fn not_found(message: impl Into<String>) -> Self {
        Self::new(Kind::NotFound, message)
    }

    /// What the input would create is kept already.
    pub fn already_exists(message: impl Into<String>) -> Self {
        Self::new(Kind::AlreadyExists, message)
    }

    /// Who is calling may not do it.
    pub fn permission_denied(message: impl Into<String>) -> Self {
        Self::new(Kind::PermissionDenied, message)
    }

    /// A quota or rate limit is used up.
    pub fn resource_exhausted(message: impl Into<String>) -> Self {
        Self::new(Kind::ResourceExhausted, message)
    }

    /// Well formed, but the current state refuses it.
    pub fn failed_precondition(message: impl Into<String>) -> Self {
        Self::new(Kind::FailedPrecondition, message)
    }

    /// A concurrent change won.
    pub fn aborted(message: impl Into<String>) -> Self {
        Self::new(Kind::Aborted, message)
    }

    /// A value past its valid range.
    pub fn out_of_range(message: impl Into<String>) -> Self {
        Self::new(Kind::OutOfRange, message)
    }

    /// Not done here.
    pub fn unimplemented(message: impl Into<String>) -> Self {
        Self::new(Kind::Unimplemented, message)
    }

    /// This side failed.
    pub fn internal(message: impl Into<String>) -> Self {
        Self::new(Kind::Internal, message)
    }

    /// A dependency is down or busy.
    pub fn unavailable(message: impl Into<String>) -> Self {
        Self::new(Kind::Unavailable, message)
    }

    /// Data is lost or corrupt.
    pub fn data_loss(message: impl Into<String>) -> Self {
        Self::new(Kind::DataLoss, message)
    }

    /// Who is calling is not known.
    pub fn unauthenticated(message: impl Into<String>) -> Self {
        Self::new(Kind::Unauthenticated, message)
    }

    /// The same, with `reason`.
    #[must_use]
    pub fn with_reason(mut self, reason: impl Into<Cow<'static, str>>) -> Self {
        self.reason = Some(reason.into());
        self
    }

    /// The same, with field `field` failing for `message`.
    #[must_use]
    pub fn field(mut self, field: impl Into<String>, message: impl Into<String>) -> Self {
        self.details.fields.push(Field {
            field: field.into(),
            message: message.into(),
        });
        self
    }

    /// The same, with metadata `key` set to `value`.
    #[must_use]
    pub fn with(mut self, key: impl Into<String>, value: impl Into<String>) -> Self {
        self.details.metadata.insert(key.into(), value.into());
        self
    }

    /// The same, saying `message` instead.
    #[must_use]
    pub fn message(mut self, message: impl Into<String>) -> Self {
        self.message = message.into();
        self
    }

    /// The same, caused by `source`.
    #[must_use]
    pub fn caused_by(mut self, source: impl Into<Source>) -> Self {
        self.source = Some(source.into());
        self
    }

    /// The same kind, reason and details, its message after `context`: what
    /// was being done. It is the cause.
    #[must_use]
    pub fn context(self, context: impl fmt::Display) -> Self {
        Self {
            kind: self.kind,
            message: format!("{context}: {}", self.message),
            reason: self.reason.clone(),
            details: self.details.clone(),
            source: None,
        }
        .caused_by(self)
    }

    /// Whether `target` is in its cause chain: Go's `errors.Is`.
    #[must_use]
    pub fn is<T: std::error::Error + PartialEq + 'static>(&self, target: &T) -> bool {
        is(self, target)
    }

    /// The first `T` in its cause chain: Go's `errors.As`.
    #[must_use]
    pub fn find<T: std::error::Error + 'static>(&self) -> Option<&T> {
        find(self)
    }
}

/// Its message; `{:#}` adds each cause after a `: `, but one the text says
/// already.
impl fmt::Display for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if !formatter.alternate() {
            return formatter.write_str(&self.message);
        }
        let mut text = self.message.clone();
        for cause in chain(self).skip(1) {
            let said = cause.to_string();
            if !text.contains(&said) {
                text.push_str(": ");
                text.push_str(&said);
            }
        }
        formatter.write_str(&text)
    }
}

/// Every part, its cause too.
impl fmt::Debug for Error {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("Error")
            .field("kind", &self.kind)
            .field("message", &self.message)
            .field("reason", &self.reason)
            .field("details", &self.details)
            .field("source", &self.source)
            .finish()
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_deref()
            .map(|source| source as &(dyn std::error::Error + 'static))
    }
}

/// A layer's own error, as an [`Error`]: what kind it is, and what a client
/// acts on. `?` turns it into an [`Error`] saying what it says, kept whole as
/// the cause, so [`is`] and [`find`] see it again.
pub trait Classify: std::error::Error + Send + Sync + 'static {
    /// What kind of failure it is.
    fn kind(&self) -> Kind;

    /// The fixed machine string a client acts on, if any.
    fn reason(&self) -> Option<&'static str> {
        None
    }

    /// The fields that failed and metadata, if any.
    fn details(&self) -> Details {
        Details::default()
    }
}

/// A layer's error by its [`Classify`], kept as the cause.
impl<E: Classify> From<E> for Error {
    fn from(error: E) -> Self {
        let mut out = Self::new(error.kind(), error.to_string());
        out.reason = error.reason().map(Cow::Borrowed);
        out.details = error.details();
        out.caused_by(error)
    }
}

/// A number the program made or stored does not fit: a request's own is
/// refused before.
impl Classify for std::num::TryFromIntError {
    fn kind(&self) -> Kind {
        Kind::Internal
    }
}

/// `Result` with [`Error`].
pub type Result<T, E = Error> = std::result::Result<T, E>;

/// What was being done, added to a failure as [`Error::context`] does.
pub trait Context<T> {
    /// The failure as an [`Error`], its message after `context`.
    ///
    /// # Errors
    /// The failure, with `context`.
    fn context(self, context: impl fmt::Display) -> Result<T>;

    /// The same, `context` made only on failure.
    ///
    /// # Errors
    /// The failure, with `context`.
    fn with_context<C: fmt::Display>(self, context: impl FnOnce() -> C) -> Result<T>;
}

impl<T, E: Into<Error>> Context<T> for std::result::Result<T, E> {
    fn context(self, context: impl fmt::Display) -> Result<T> {
        self.map_err(|error| error.into().context(context))
    }

    fn with_context<C: fmt::Display>(self, context: impl FnOnce() -> C) -> Result<T> {
        self.map_err(|error| error.into().context(context()))
    }
}

/// A missing value: internal, saying `context`. A value a caller asked for
/// and is not kept is [`Error::not_found`], built where that is known.
impl<T> Context<T> for Option<T> {
    fn context(self, context: impl fmt::Display) -> Result<T> {
        self.ok_or_else(|| Error::internal(context.to_string()))
    }

    fn with_context<C: fmt::Display>(self, context: impl FnOnce() -> C) -> Result<T> {
        self.ok_or_else(|| Error::internal(context().to_string()))
    }
}

/// A foreign error (`std::io`, `reqwest`, `serde_json`, ...) as an [`Error`]
/// of the kind only the place it happens knows: [`Error::wrap`], kept as the
/// cause.
pub trait Wrap<T> {
    /// The failure as an [`Error`] of `kind`, saying what it says.
    ///
    /// # Errors
    /// The failure, wrapped.
    fn wrap(self, kind: Kind) -> Result<T>;
}

impl<T, E: std::error::Error + Send + Sync + 'static> Wrap<T> for std::result::Result<T, E> {
    fn wrap(self, kind: Kind) -> Result<T> {
        self.map_err(|error| Error::wrap(kind, error))
    }
}

/// [`Error`]'s builders on a `Result` whose error converts into one: the
/// error converted (`?`'s way), then built on; an `Ok` untouched.
pub trait ResultExt<T> {
    /// The error with `reason`: [`Error::with_reason`].
    ///
    /// # Errors
    /// The error, with `reason`.
    fn with_reason(self, reason: &'static str) -> Result<T>;

    /// The error with field `field` failing for `why`: [`Error::field`].
    ///
    /// # Errors
    /// The error, with the field.
    fn field(self, field: impl Into<String>, why: impl Into<String>) -> Result<T>;

    /// The error of kind `kind`, all else kept: [`Error::with_kind`].
    ///
    /// # Errors
    /// The error, of `kind`.
    fn with_kind(self, kind: Kind) -> Result<T>;

    /// `None` for a [`Kind::NotFound`] error: a missing row the caller takes
    /// as normal.
    ///
    /// # Errors
    /// Any other error, unchanged.
    fn optional(self) -> Result<Option<T>>;
}

impl<T, E: Into<Error>> ResultExt<T> for std::result::Result<T, E> {
    fn with_reason(self, reason: &'static str) -> Result<T> {
        self.map_err(|error| error.into().with_reason(reason))
    }

    fn field(self, field: impl Into<String>, why: impl Into<String>) -> Result<T> {
        self.map_err(|error| error.into().field(field, why))
    }

    fn with_kind(self, kind: Kind) -> Result<T> {
        self.map_err(|error| error.into().with_kind(kind))
    }

    fn optional(self) -> Result<Option<T>> {
        match self.map_err(Into::into) {
            Ok(value) => Ok(Some(value)),
            Err(error) if error.kind == Kind::NotFound => Ok(None),
            Err(error) => Err(error),
        }
    }
}

/// `error` and each of its causes, outermost first.
pub fn chain<'a>(
    error: &'a (dyn std::error::Error + 'static),
) -> impl Iterator<Item = &'a (dyn std::error::Error + 'static)> {
    std::iter::successors(Some(error), |error| error.source())
}

/// Whether `target` is in `error`'s cause chain: Go's `errors.Is`. Works
/// through any error that keeps its causes.
#[must_use]
pub fn is<T: std::error::Error + PartialEq + 'static>(
    error: &(dyn std::error::Error + 'static),
    target: &T,
) -> bool {
    chain(error).any(|cause| cause.downcast_ref::<T>() == Some(target))
}

/// The first `T` in `error`'s cause chain: Go's `errors.As`.
#[must_use]
pub fn find<'a, T: std::error::Error + 'static>(
    error: &'a (dyn std::error::Error + 'static),
) -> Option<&'a T> {
    chain(error).find_map(<dyn std::error::Error>::downcast_ref::<T>)
}

/// Returns early with an [`Error`] of kind `$kind` (a [`Kind`] variant's
/// name), its message formatted as `format!` does; or with any error value
/// (`bail!(rpc::Error::Timeout(..))`), converted by `Into` as `?` does.
/// After the kind, `reason = ".."` sets the reason and `field = expr` the
/// field that failed (in this order); with a field the message is
/// `"{field}: {message}"` and the field says `message`.
///
/// ```
/// fn wallet(id: &str) -> error::Result<()> {
///     error::bail!(NotFound, "no wallet {id}");
/// }
/// let error = wallet("w1").unwrap_err();
/// assert_eq!((error.kind, error.message.as_str()), (error::Kind::NotFound, "no wallet w1"));
///
/// fn tag(tag: &str) -> Result<(), String> {
///     error::bail!(format!("bad tag {tag}"));
/// }
/// assert_eq!(tag("x").unwrap_err(), "bad tag x");
///
/// fn name(name: &str) -> error::Result<()> {
///     error::ensure!(name.len() <= 8, InvalidArgument, reason = "too_long", field = "name", "at most 8 characters");
///     Ok(())
/// }
/// let error = name("far too long").unwrap_err();
/// assert_eq!(error.message, "name: at most 8 characters");
/// assert_eq!(error.reason.as_deref(), Some("too_long"));
/// assert_eq!(error.details.fields[0].field, "name");
/// ```
#[macro_export]
macro_rules! bail {
    ($kind:ident, reason = $reason:expr, field = $field:expr, $($message:tt)+) => {
        $crate::bail!(@build $kind, ::core::option::Option::Some($reason), ::core::option::Option::Some(::std::string::String::from($field)), $($message)+)
    };
    ($kind:ident, reason = $reason:expr, $($message:tt)+) => {
        $crate::bail!(@build $kind, ::core::option::Option::Some($reason), ::core::option::Option::None, $($message)+)
    };
    ($kind:ident, field = $field:expr, $($message:tt)+) => {
        $crate::bail!(@build $kind, ::core::option::Option::None, ::core::option::Option::Some(::std::string::String::from($field)), $($message)+)
    };
    (@build $kind:ident, $reason:expr, $field:expr, $($message:tt)+) => {
        return ::core::result::Result::Err(::core::convert::Into::into($crate::Error::__bail(
            $crate::Kind::$kind,
            ::std::format!($($message)+),
            $reason,
            $field,
        )))
    };
    ($kind:ident, $($message:tt)+) => {
        return ::core::result::Result::Err(::core::convert::Into::into($crate::Error::new(
            $crate::Kind::$kind,
            ::std::format!($($message)+),
        )))
    };
    ($error:expr $(,)?) => {
        return ::core::result::Result::Err(::core::convert::Into::into($error))
    };
}

/// Returns early unless `$condition` holds, as [`bail!`] does: with an
/// [`Error`] of kind `$kind` and a formatted message, or with any error value.
///
/// ```
/// fn spend(amount: i64) -> error::Result<i64> {
///     error::ensure!(amount > 0, InvalidArgument, "amount {amount} must be positive");
///     Ok(amount)
/// }
/// assert_eq!(spend(-1).unwrap_err().message, "amount -1 must be positive");
///
/// fn host(host: Option<&str>) -> Result<(), String> {
///     error::ensure!(host.is_some(), "an endpoint must name a host".to_owned());
///     Ok(())
/// }
/// assert!(host(None).is_err());
/// ```
#[macro_export]
macro_rules! ensure {
    ($condition:expr, $kind:ident, reason = $reason:expr, field = $field:expr, $($message:tt)+) => {
        if !$condition {
            $crate::bail!($kind, reason = $reason, field = $field, $($message)+);
        }
    };
    ($condition:expr, $kind:ident, reason = $reason:expr, $($message:tt)+) => {
        if !$condition {
            $crate::bail!($kind, reason = $reason, $($message)+);
        }
    };
    ($condition:expr, $kind:ident, field = $field:expr, $($message:tt)+) => {
        if !$condition {
            $crate::bail!($kind, field = $field, $($message)+);
        }
    };
    ($condition:expr, $kind:ident, $($message:tt)+) => {
        if !$condition {
            $crate::bail!($kind, $($message)+);
        }
    };
    ($condition:expr, $error:expr $(,)?) => {
        if !$condition {
            $crate::bail!($error);
        }
    };
}

/// Branches on which error is in a cause chain, as `match` does on a value:
/// each arm names a type, a pattern of it and an optional guard; the first arm
/// whose type [`find`] gets, matching its pattern and guard, runs. The `_` arm
/// is required and comes last. It is an `if`/`else` chain, so it gives a
/// value, and `return` and `?` in an arm leave the enclosing function. It
/// takes the error itself (`*error` for a reference); a pattern binds by
/// reference.
///
/// ```
/// # #[derive(Debug, PartialEq)] struct Busy(u32);
/// # impl std::fmt::Display for Busy { fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result { f.write_str("busy") } }
/// # impl std::error::Error for Busy {}
/// # impl error::Classify for Busy { fn kind(&self) -> error::Kind { error::Kind::Unavailable } }
/// use error::Context as _;
///
/// let err = Err::<(), _>(Busy(3)).context("saving").unwrap_err();
/// let wait = error::on!(err, {
///     Busy as Busy(seconds) if *seconds > 60 => None,
///     Busy as Busy(seconds) => Some(*seconds),
///     _ => None,
/// });
/// assert_eq!(wait, Some(3));
/// ```
#[macro_export]
macro_rules! on {
    ($error:expr, { $($arms:tt)* }) => {{
        let error = &$error;
        $crate::on!(@arm error; $($arms)*)
    }};
    (@arm $error:ident; _ => $body:expr $(,)?) => { $body };
    (@arm $error:ident; $type:ty as $pattern:pat $(if $guard:expr)? => $body:expr, $($rest:tt)*) => {
        if let ::core::option::Option::Some($pattern) = $crate::find::<$type>($error) $(&& ($guard))? {
            $body
        } else {
            $crate::on!(@arm $error; $($rest)*)
        }
    };
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn optional_takes_only_not_found_as_none() {
        let found: Result<u8> = Ok(1);
        assert_eq!(found.optional().unwrap(), Some(1));
        let missing: Result<u8> = Err(Error::not_found("no wallet"));
        assert_eq!(missing.optional().unwrap(), None);
        let failed: Result<u8> = Err(Error::internal("the store failed"));
        assert_eq!(failed.optional().unwrap_err().kind, Kind::Internal);
    }

    #[test]
    fn the_body_has_each_part_only_when_set() {
        let plain = serde_json::to_value(Error::not_found("no such wallet")).unwrap();
        assert_eq!(
            plain,
            json!({"kind": "not_found", "message": "no such wallet"})
        );
        let full = Error::invalid_argument("bad input")
            .with_reason("weak_password")
            .field("password", "at least 12 characters")
            .with("min", "12");
        assert_eq!(
            serde_json::to_value(&full).unwrap(),
            json!({
                "kind": "invalid_argument",
                "message": "bad input",
                "reason": "weak_password",
                "details": {
                    "fields": [{"field": "password", "message": "at least 12 characters"}],
                    "metadata": {"min": "12"},
                },
            })
        );
    }

    #[test]
    fn a_kind_names_itself_as_serde_does() {
        use Kind::*;
        let kinds = [
            Cancelled,
            Unknown,
            InvalidArgument,
            DeadlineExceeded,
            NotFound,
            AlreadyExists,
            PermissionDenied,
            ResourceExhausted,
            FailedPrecondition,
            Aborted,
            OutOfRange,
            Unimplemented,
            Internal,
            Unavailable,
            DataLoss,
            Unauthenticated,
        ];
        for kind in kinds {
            assert_eq!(serde_json::to_value(kind).unwrap(), json!(kind.as_str()));
        }
        assert_eq!(Kind::DeadlineExceeded.to_string(), "deadline_exceeded");
    }

    #[test]
    fn a_body_parses_back_the_same() {
        let body = json!({
            "kind": "permission_denied",
            "message": "no",
            "reason": "missing_scope",
            "details": {"metadata": {"scope": "wallets:read"}},
        });
        let error: Error = serde_json::from_value(body.clone()).unwrap();
        assert_eq!(error.kind, Kind::PermissionDenied);
        assert_eq!(error.reason.as_deref(), Some("missing_scope"));
        assert_eq!(serde_json::to_value(&error).unwrap(), body);
    }

    #[test]
    fn a_wrapped_error_keeps_its_cause_and_never_sends_it() {
        let cause = std::io::Error::other("disk gone");
        let error = Error::wrap(Kind::Unavailable, cause).message("store down");
        assert_eq!(error.to_string(), "store down");
        assert_eq!(format!("{error:#}"), "store down: disk gone");
        let source = std::error::Error::source(&error).unwrap();
        assert!(source.downcast_ref::<std::io::Error>().is_some());
        assert_eq!(
            serde_json::to_value(&error).unwrap(),
            json!({"kind": "unavailable", "message": "store down"})
        );
    }

    #[derive(Debug, PartialEq)]
    enum Amount {
        Negative,
        Precision(u32),
    }

    impl fmt::Display for Amount {
        fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            match self {
                Self::Negative => formatter.write_str("amount must not be negative"),
                Self::Precision(digits) => write!(formatter, "at most {digits} decimals"),
            }
        }
    }

    impl std::error::Error for Amount {}

    impl Classify for Amount {
        fn kind(&self) -> Kind {
            Kind::InvalidArgument
        }

        fn reason(&self) -> Option<&'static str> {
            Some(match self {
                Self::Negative => "negative_amount",
                Self::Precision(_) => "amount_precision",
            })
        }
    }

    fn parse(text: &str) -> Result<u32, Amount> {
        if text.starts_with('-') {
            return Err(Amount::Negative);
        }
        Err(Amount::Precision(8))
    }

    fn price(text: &str) -> Result<u32> {
        let amount = parse(text).context("reading the price")?;
        Ok(amount)
    }

    #[test]
    fn a_layer_error_keeps_its_kind_through_context_and_is_found_again() {
        let error = price("-1").unwrap_err();
        assert_eq!(error.kind, Kind::InvalidArgument);
        assert_eq!(error.reason.as_deref(), Some("negative_amount"));
        assert_eq!(
            error.to_string(),
            "reading the price: amount must not be negative"
        );
        assert_eq!(
            format!("{error:#}"),
            "reading the price: amount must not be negative"
        );
        assert!(error.is(&Amount::Negative));
        assert!(!error.is(&Amount::Precision(8)));
        let other = price("1").unwrap_err();
        assert_eq!(other.find::<Amount>(), Some(&Amount::Precision(8)));
        let boxed: Box<dyn std::error::Error + Send + Sync> = Box::new(other);
        assert!(is(boxed.as_ref(), &Amount::Precision(8)));
    }

    #[test]
    fn a_foreign_error_is_wrapped_with_its_kind_and_kept() {
        let read: std::result::Result<(), _> = Err(std::io::Error::other("disk gone"));
        let error = read.wrap(Kind::Unavailable).context("reading").unwrap_err();
        assert_eq!(error.kind, Kind::Unavailable);
        assert_eq!(error.to_string(), "reading: disk gone");
        assert!(error.find::<std::io::Error>().is_some());
    }

    fn act(error: &Error) -> String {
        let label = crate::on!(*error, {
            Amount as Amount::Precision(digits) if *digits > 10 => "too fine",
            Amount as Amount::Precision(_) => "precision",
            std::io::Error as io if io.kind() == std::io::ErrorKind::NotFound => {
                return "missing".to_owned();
            },
            Amount as _ => "amount",
            _ => "other",
        });
        format!("{label} ({})", error.kind.http_status())
    }

    #[test]
    fn on_takes_the_first_arm_whose_type_pattern_and_guard_match() {
        assert_eq!(act(&price("1").unwrap_err()), "precision (400)");
        assert_eq!(act(&price("-1").unwrap_err()), "amount (400)");
        let missing: std::result::Result<(), _> =
            Err(std::io::Error::from(std::io::ErrorKind::NotFound));
        assert_eq!(act(&missing.wrap(Kind::NotFound).unwrap_err()), "missing");
        assert_eq!(act(&Error::internal("x")), "other (500)");
    }

    #[test]
    fn wrapping_an_error_says_each_cause_once() {
        let inner = Error::not_found("no wallet");
        let wrapped = Error::wrap(Kind::Internal, inner);
        assert_eq!(wrapped.message, "no wallet");
        let parsed: std::result::Result<u8, _> = "x".parse::<u8>();
        let error = parsed
            .wrap(Kind::InvalidArgument)
            .with_kind(Kind::OutOfRange)
            .with_reason("bad_number")
            .field("count", "not a number")
            .unwrap_err();
        assert_eq!(error.kind, Kind::OutOfRange);
        assert_eq!(error.reason.as_deref(), Some("bad_number"));
        assert_eq!(error.details.fields[0].field, "count");
        assert!(error.find::<std::num::ParseIntError>().is_some());
    }

    #[test]
    fn bail_takes_a_reason_and_a_field() {
        fn check(index: usize, ok: bool) -> Result<()> {
            ensure!(
                ok,
                InvalidArgument,
                field = format!("items.{index}.id"),
                "required"
            );
            bail!(NotFound, reason = "gone", "item {index} is gone");
        }
        let error = check(2, false).unwrap_err();
        assert_eq!(error.message, "items.2.id: required");
        assert_eq!(error.details.fields[0].message, "required");
        assert_eq!(error.reason, None);
        let gone = check(3, true).unwrap_err();
        assert_eq!(
            (gone.kind, gone.reason.as_deref()),
            (Kind::NotFound, Some("gone"))
        );
    }

    #[test]
    fn a_missing_value_is_internal() {
        let error = None::<u8>.context("no tip").unwrap_err();
        assert_eq!(error.kind, Kind::Internal);
        assert_eq!(error.message, "no tip");
    }

    #[test]
    fn a_kind_has_its_http_status() {
        assert_eq!(Kind::Unauthenticated.http_status(), 401);
        assert_eq!(Kind::FailedPrecondition.http_status(), 422);
        assert_eq!(Kind::AlreadyExists.http_status(), 409);
    }
}
