//! Who may submit a form.
//!
//! Validation answers "is this input acceptable". It says nothing about whether
//! the person sending it was allowed to send anything at all, and a form
//! handler that validates carefully and never asks is a form anybody can post
//! to. That is the usual way it goes wrong: nobody decided to leave it open, the
//! question just was never in front of them.
//!
//! So the entry points that take an [`Authorization`] have no version without
//! one. Forgetting it is a compile error — `validate_authorized` wants three
//! arguments and was given two — and the way to leave a form open on purpose is
//! to write [`Authorization::anyone`], where a reviewer can see it.
//!
//! It is checked *before* the rules run. A refused caller learns nothing about
//! which fields were wrong, which is the same reason a login form does not say
//! whether the account exists.

use rustlavel_http::Request;

/// Who is allowed to submit a validated form.
///
/// ```
/// # use rustlavel_validation::Authorization;
/// // A public sign-up form.
/// let open = Authorization::anyone();
///
/// // Anything the request can answer: a session, a token, a role, a header.
/// let signed_in = Authorization::check(|request| request.header("authorization").is_some());
/// # let _ = (open, signed_in);
/// ```
pub struct Authorization {
    allows: Box<dyn FnOnce(&Request) -> bool + Send>,
}

impl Authorization {
    /// Anyone who can reach the route may submit. Writing it is the point: an
    /// open form is a decision, and this is where it is recorded.
    pub fn anyone() -> Self {
        Authorization { allows: Box::new(|_| true) }
    }

    /// Whoever `allowed` says yes to.
    ///
    /// The check is the application's own, because the answer lives in the
    /// application's own types — this crate does not know what a user is, and
    /// should not: the session, the token guard and the role store are separate
    /// packages and none of them is a dependency of validation. Read the
    /// identity the guard left on the request, or ask the role store, inside the
    /// closure.
    pub fn check(allowed: impl FnOnce(&Request) -> bool + Send + 'static) -> Self {
        Authorization { allows: Box::new(allowed) }
    }

    /// Nobody. For a form that is being written and should refuse everything
    /// until somebody decides.
    pub fn nobody() -> Self {
        Authorization { allows: Box::new(|_| false) }
    }

    pub(crate) fn allows(self, request: &Request) -> bool {
        (self.allows)(request)
    }
}

impl std::fmt::Debug for Authorization {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Authorization { .. }")
    }
}
