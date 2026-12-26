//! rustlavel-validation: Laravel-style validation, written from scratch.
//!
//! Rules are declared the way they are in Laravel — as a string — or built with
//! methods when the compiler should check them:
//!
//! ```no_run
//! # use rustlavel_validation::{validate_authorized, Authorization, Rule, Validator};
//! # use rustlavel_http::Request;
//! # async fn example(request: &mut Request) {
//! let data = validate_authorized(
//!     request,
//!     Authorization::anyone(),
//!     &[("email", "required|email"), ("age", "integer|min:18")],
//! )
//! .await
//! .unwrap();
//!
//! // the same rules, checked at compile time
//! let same = Validator::authorized(request, Authorization::anyone())
//!     .rule("email", Rule::required().email())
//!     .rule("age", Rule::integer().min(18))
//!     .validate();
//! # let _ = (data, same);
//! # }
//! ```
//!
//! ## Who may submit
//!
//! Every entry point that validates a request takes an [`Authorization`], and
//! there is no version without one. Validation says whether the input is
//! acceptable; it says nothing about whether the sender was allowed to send it,
//! and a form that validates carefully and never asks is open to anybody who
//! finds the route. Forgetting the argument is a compile error, and leaving a
//! form open on purpose is spelled [`Authorization::anyone`], where a reviewer
//! can see it. A refused caller gets `403` before any rule runs, and so learns
//! nothing about the fields.
//!
//! `validate` and `Validator::from_request` take no authorization. They still
//! work and are deprecated for that reason.
//!
//! A failure is an [`Errors`] — field to messages — which turns into Laravel's
//! `422` body, `{"message": "...", "errors": {"email": ["..."]}}`, for a client
//! that wants JSON, and a plain `422` for a browser.
//!
//! ## Why the entry point is async
//!
//! Nothing here awaits yet. It is async because the rules that come next —
//! Laravel's `unique` and `exists` — must ask the database, and this project
//! treats a stable API as a feature. Better one `.await` today than a breaking
//! signature change the week `rustlavel-db` lands.
//!
//! ## Using `?` in a handler
//!
//! [`Errors`] implements [`IntoResponse`], so a handler can hand one straight
//! back. Rust's orphan rules stop this crate from also implementing that trait
//! for `Result<_, Errors>` — `Result` belongs to `core` and the trait belongs to
//! `rustlavel-http` — so [`attempt`] bridges the gap and lets the body of a
//! handler use `?` as normal:
//!
//! ```no_run
//! # use rustlavel_validation::{attempt, validate_authorized, Authorization};
//! # use rustlavel_http::{IntoResponse, Request, Response};
//! async fn store(mut request: Request) -> impl IntoResponse {
//!     attempt(async move {
//!         let data = validate_authorized(
//!             &mut request,
//!             Authorization::anyone(),
//!             &[("email", "required|email")],
//!         )
//!         .await?;
//!         Ok(Response::json(data.into_json()))
//!     })
//!     .await
//! }
//! ```

pub mod authorization;
pub mod check;
pub mod errors;
pub mod input;
pub mod messages;
pub mod rule;
pub mod validator;

pub use authorization::Authorization;
pub use errors::Errors;
pub use input::Input;
pub use messages::{Messages, SizeKind};
pub use rule::{IntoRules, Rule, Rules};
pub use validator::{Validated, Validator};

use rustlavel_http::{IntoResponse, Request, Response};
use std::future::Future;

/// Validate a request against Laravel-style rule strings, on behalf of whoever
/// `authorization` allows.
///
/// A caller it refuses gets a [`Errors::forbidden`] — `403` — and no rule runs.
/// See [`Authorization`] for why this takes one and the older [`validate`] does
/// not.
///
/// # Panics
///
/// If a rule spec is malformed, as [`validate`] does.
pub async fn validate_authorized(
    request: &mut Request,
    authorization: Authorization,
    rules: &[(&str, &str)],
) -> Result<Validated, Errors> {
    Validator::authorized(request, authorization).rules(rules).validate()
}

/// Validate a request against Laravel-style rule strings.
///
/// Takes no [`Authorization`]: a form validated this way is open to whoever
/// finds the route, and nothing records that anybody chose that.
///
/// The shortest path from a request to trusted data: on success the validated
/// subset comes back, on failure an [`Errors`] that already knows whether the
/// client wanted JSON.
///
/// # Panics
///
/// If a rule spec is malformed. A bad spec is a bug in the source rather than
/// bad input from a user, and the panic carries the parser's message — which
/// names the rule and suggests the one that was meant. Use [`Rules::parse`]
/// when the spec comes from data instead of from code.
#[deprecated(
    note = "use `validate_authorized(request, Authorization::anyone(), rules)` — or a real check — so the form says who may submit it"
)]
pub async fn validate(request: &mut Request, rules: &[(&str, &str)]) -> Result<Validated, Errors> {
    Validator::for_request(request).rules(rules).validate()
}

/// Run a handler body that uses `?`, turning a validation failure into its
/// `422` response instead of letting it escape as a server error.
///
/// See the crate documentation for why this exists rather than an
/// `IntoResponse` implementation on `Result<_, Errors>`.
pub async fn attempt<T: IntoResponse>(body: impl Future<Output = Result<T, Errors>>) -> Response {
    match body.await {
        Ok(value) => value.into_response(),
        Err(errors) => errors.into_response(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustlavel_core::Json;
    use rustlavel_http::{Method, Status};
    use std::task::{Context, Poll};

    /// Drive a future to completion without a runtime.
    ///
    /// Validation never awaits I/O, so one poll always finishes it; pulling in
    /// an executor to prove that would only slow the test suite down.
    fn block_on<F: Future>(future: F) -> F::Output {
        let mut context = Context::from_waker(std::task::Waker::noop());
        let mut future = std::pin::pin!(future);
        match future.as_mut().poll(&mut context) {
            Poll::Ready(output) => output,
            Poll::Pending => panic!("a validation future must never need a runtime"),
        }
    }

    #[test]
    fn the_entry_point_returns_the_validated_subset_of_a_request() {
        let mut request = Request::new(Method::Post, "/users")
            .with_json(Json::object([("email", "ada@example.com".into()), ("age", 36.into())]));

        let data = block_on(validate_authorized(
            &mut request,
            Authorization::anyone(),
            &[("email", "required|email"), ("age", "integer|min:18")],
        ))
        .unwrap();

        assert_eq!(data.string("email").as_deref(), Some("ada@example.com"));
        assert_eq!(data.integer("age"), Some(36));
    }

    #[test]
    fn the_entry_point_returns_errors_shaped_like_laravels_422() {
        let mut request = Request::new(Method::Post, "/users")
            .with_json(Json::object([("email", "nope".into()), ("age", 12.into())]));

        let errors = block_on(validate_authorized(
            &mut request,
            Authorization::anyone(),
            &[("email", "required|email"), ("age", "integer|min:18")],
        ))
        .unwrap_err();

        assert_eq!(
            errors.to_json().to_string(),
            r#"{"errors":{"age":["The age field must be at least 18."],"email":["The email field must be a valid email address."]},"message":"The age field must be at least 18. (and 1 more error)"}"#
        );
    }

    #[test]
    fn a_handler_body_using_the_question_mark_answers_422() {
        let mut request = Request::new(Method::Post, "/api/users")
            .with_json(Json::object([("email", "nope".into())]));

        let response = block_on(attempt(async move {
            let data = validate_authorized(
                &mut request,
                Authorization::anyone(),
                &[("email", "required|email")],
            )
            .await?;
            Ok(Response::json(data.into_json()))
        }));

        assert_eq!(response.status, Status::UNPROCESSABLE);
        assert_eq!(response.headers.content_type(), Some("application/json"));
        assert!(response.body_string().contains(r#""errors":{"email":["#));
    }

    #[test]
    fn a_handler_body_that_validates_answers_with_its_own_response() {
        let mut request = Request::new(Method::Post, "/api/users")
            .with_json(Json::object([("email", "ada@example.com".into())]));

        let response = block_on(attempt(async move {
            let data = validate_authorized(
                &mut request,
                Authorization::anyone(),
                &[("email", "required|email")],
            )
            .await?;
            Ok(Response::json(data.into_json()))
        }));

        assert_eq!(response.status, Status::OK);
        assert_eq!(response.body_string(), r#"{"email":"ada@example.com"}"#);
    }

    #[test]
    fn a_browser_submission_fails_with_a_plain_422() {
        let mut request = Request::new(Method::Post, "/register").with_form(&[("email", "nope")]);

        let response = block_on(attempt(async move {
            let data = validate_authorized(
                &mut request,
                Authorization::anyone(),
                &[("email", "required|email")],
            )
            .await?;
            Ok(Response::json(data.into_json()))
        }));

        assert_eq!(response.status, Status::UNPROCESSABLE);
        assert_eq!(response.headers.content_type(), Some("text/plain"));
        assert_eq!(response.body_string(), "The email field must be a valid email address.");
    }

    fn post() -> Request {
        Request::new(Method::Post, "/users")
            .with_json(Json::object([("email", "nope".into())]))
            .with_header("accept", "application/json")
    }

    #[test]
    fn a_caller_the_authorization_refuses_gets_403_and_no_field_messages() {
        let mut request = post();

        let errors = block_on(validate_authorized(
            &mut request,
            Authorization::nobody(),
            &[("email", "required|email")],
        ))
        .unwrap_err();

        // The email is invalid, and the refused caller is not told so.
        assert!(errors.is_forbidden());
        assert!(errors.all().is_empty(), "{errors:?}");
        let response = errors.into_response();
        assert_eq!(response.status, Status::FORBIDDEN);
        assert_eq!(response.body_string(), r#"{"message":"This action is unauthorized."}"#);
    }

    #[test]
    fn a_refusal_is_403_for_a_browser_too_and_never_a_redirect() {
        let mut request = Request::new(Method::Post, "/register").with_form(&[("email", "nope")]);

        let response = block_on(attempt(async move {
            let data = validate_authorized(
                &mut request,
                Authorization::nobody(),
                &[("email", "required|email")],
            )
            .await?;
            Ok(Response::json(data.into_json()))
        }));

        assert_eq!(response.status, Status::FORBIDDEN);
        assert_eq!(response.body_string(), "This action is unauthorized.");
    }

    #[test]
    fn the_authorization_is_asked_about_this_request() {
        let allowed = |token: &str| {
            let mut request = Request::new(Method::Post, "/users")
                .with_json(Json::object([("email", "ada@example.com".into())]))
                .with_header("x-token", token);
            block_on(validate_authorized(
                &mut request,
                Authorization::check(|request| request.header("x-token") == Some("let-me-in")),
                &[("email", "required|email")],
            ))
        };

        assert!(allowed("let-me-in").is_ok());
        assert!(allowed("guess").unwrap_err().is_forbidden());
    }

    #[test]
    fn a_refused_validator_does_not_pass_whatever_the_input() {
        // `passes` asks `errors().is_empty()`; a refusal has no field messages,
        // and reading that as "valid" would turn a 403 into a success.
        let mut request = Request::new(Method::Post, "/users")
            .with_json(Json::object([("email", "ada@example.com".into())]));
        let validator = Validator::authorized(&mut request, Authorization::nobody())
            .rule("email", "required|email");

        assert!(validator.fails());
        assert!(!validator.passes());
    }

    #[test]
    #[allow(deprecated)]
    fn the_deprecated_entry_points_still_work_for_existing_code() {
        let mut request = Request::new(Method::Post, "/users")
            .with_json(Json::object([("email", "ada@example.com".into())]));

        let data = block_on(validate(&mut request, &[("email", "required|email")])).unwrap();
        assert_eq!(data.string("email").as_deref(), Some("ada@example.com"));

        let checked =
            Validator::from_request(&mut request).rule("email", "required|email").validate();
        assert!(checked.is_ok());
    }
}
