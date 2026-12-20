//! The guard in front of the routes that change this host.
//!
//! Most of this server is a data surface: reading pastes and tiles, and adding
//! a paste, are what it is for, and they stay open. A handful of routes are
//! not — they run a program, or rewrite state the whole spool is read from.
//! Those need a session, the same one the tile actuators use
//! ([`crate::tile_host::session_allowed`]): one login per browser, or
//! `x-tile-token` per request for a script.
//!
//! This is a middleware rather than a check in each handler for one reason: a
//! new route that begins with a gated prefix is gated, and a route cannot
//! forget. The list is the whole policy, and it is short enough to read.

use std::future::{ready, Ready};
use std::pin::Pin;
use std::rc::Rc;

use actix_web::body::EitherBody;
use actix_web::dev::{forward_ready, Service, ServiceRequest, ServiceResponse, Transform};
use actix_web::http::Method;
use actix_web::{Error, HttpResponse};
use futures_util::future::LocalBoxFuture;

/// Prefix and reason. A request to it that changes anything needs a session.
///
/// Deliberately not here: `POST /paste` and the other paste-creating routes
/// (that is the product), the mesh and blackboard stubs (they answer without
/// touching anything), and `/api/git/reindex`, which only flushes a cache this
/// process already holds.
pub const SENSITIVE: &[(&str, &str)] = &[
    (
        "/plugin/",
        "it runs a registered plugin, and a plugin may run a program",
    ),
    (
        "/api/priority/scan",
        "it rescans the spool and rewrites the queue",
    ),
    ("/api/tiles/reload", "it rebuilds the mount table"),
    ("/upgrade", "it rewrites every paste record"),
];

/// Which mutation this request is, if it is one. `None` means "let it through".
pub fn guarded(method: &Method, path: &str) -> Option<&'static str> {
    let writes = matches!(
        method,
        &Method::POST | &Method::PUT | &Method::PATCH | &Method::DELETE
    );
    if !writes {
        return None;
    }
    SENSITIVE
        .iter()
        .find(|(prefix, _)| under(prefix, path))
        .map(|(_, why)| *why)
}

/// A prefix ending in `/` covers everything below it; one that does not must end
/// a path segment, so `/upgrade` does not catch `/upgrades-of-nothing`.
fn under(prefix: &str, path: &str) -> bool {
    match path.strip_prefix(prefix) {
        Some(rest) => prefix.ends_with('/') || rest.is_empty() || rest.starts_with('/'),
        None => false,
    }
}

pub struct Guard;

impl<S, B> Transform<S, ServiceRequest> for Guard
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type InitError = ();
    type Transform = GuardMiddleware<S>;
    type Future = Ready<Result<Self::Transform, Self::InitError>>;

    fn new_transform(&self, service: S) -> Self::Future {
        ready(Ok(GuardMiddleware {
            service: Rc::new(service),
        }))
    }
}

pub struct GuardMiddleware<S> {
    service: Rc<S>,
}

impl<S, B> Service<ServiceRequest> for GuardMiddleware<S>
where
    S: Service<ServiceRequest, Response = ServiceResponse<B>, Error = Error> + 'static,
    B: 'static,
{
    type Response = ServiceResponse<EitherBody<B>>;
    type Error = Error;
    type Future = LocalBoxFuture<'static, Result<Self::Response, Self::Error>>;

    forward_ready!(service);

    fn call(&self, req: ServiceRequest) -> Self::Future {
        if let Some(why) = guarded(req.method(), req.path()) {
            if let Err((status, message)) = crate::tile_host::session_allowed(req.request()) {
                let (http_req, _payload) = req.into_parts();
                let path = http_req.path().to_string();
                log::warn!("refused {path}: {why}");
                let body = format!(
                    "{path} is a mutation that needs a session: {why}.\n{message}\n"
                );
                let response = HttpResponse::build(
                    actix_web::http::StatusCode::from_u16(status)
                        .unwrap_or(actix_web::http::StatusCode::UNAUTHORIZED),
                )
                .insert_header(("x-tile-auth", "required"))
                .content_type("text/plain; charset=utf-8")
                .body(body);
                return Box::pin(async {
                    Ok(ServiceResponse::new(http_req, response).map_into_right_body())
                });
            }
        }
        let service = Rc::clone(&self.service);
        Box::pin(async move { service.call(req).await.map(|res| res.map_into_left_body()) })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_code_running_and_state_rewriting_routes_are_guarded() {
        for (method, path) in [
            (Method::POST, "/plugin/repo-onboard/20260101_000000_x"),
            (Method::POST, "/plugin/nora"),
            (Method::POST, "/api/priority/scan"),
            (Method::POST, "/api/tiles/reload"),
            (Method::POST, "/upgrade"),
            (Method::PUT, "/upgrade"),
        ] {
            assert!(guarded(&method, path).is_some(), "{method} {path}");
        }
    }

    #[test]
    fn reading_the_same_routes_is_not_a_mutation() {
        for path in ["/plugin/nora", "/api/priority/scan", "/api/tiles/reload", "/tiles"] {
            assert_eq!(guarded(&Method::GET, path), None, "GET {path}");
        }
    }

    #[test]
    fn the_product_stays_open() {
        // The point of the server: add a paste, read one. And a prefix that
        // merely starts with a guarded word is not that word's route.
        for (method, path) in [
            (Method::POST, "/paste"),
            (Method::POST, "/paste-form"),
            (Method::POST, "/api/report-bug"),
            (Method::POST, "/api/priority/decide"),
            (Method::POST, "/upgrades-of-nothing"),
            (Method::GET, "/paste/20260101_000000_x"),
        ] {
            assert_eq!(guarded(&method, path), None, "{method} {path}");
        }
    }
}
