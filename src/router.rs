//! # Usage with Server
//!
//! The router composes with the [`crate::serve`] helper to form a complete HTTP
//! server stack:
//!
//! ```rust,no_run
//! use bytes::Bytes;
//! use hyper::{Method, Request, Response, StatusCode};
//! use hyperlite::{serve, success, BoxBody, Router};
//! use http_body_util::Full;
//! use std::net::SocketAddr;
//! use std::sync::Arc;
//!
//! #[derive(Clone)]
//! struct AppState;
//!
//! async fn list_users(
//!     _req: Request<BoxBody>,
//!     _state: Arc<AppState>,
//! ) -> Result<Response<Full<Bytes>>, hyperlite::BoxError> {
//!     Ok(success(StatusCode::OK, "ok"))
//! }
//!
//! async fn create_user(
//!     _req: Request<BoxBody>,
//!     _state: Arc<AppState>,
//! ) -> Result<Response<Full<Bytes>>, hyperlite::BoxError> {
//!     Ok(success(StatusCode::CREATED, "created"))
//! }
//!
//! #[tokio::main]
//! async fn main() -> Result<(), hyperlite::BoxError> {
//!     let router = Router::new(AppState)
//!         .route("/api/users", Method::GET, Arc::new(|req, state| Box::pin(list_users(req, state))))
//!         .route("/api/users", Method::POST, Arc::new(|req, state| Box::pin(create_user(req, state))));
//!
//!     let addr: SocketAddr = "127.0.0.1:3000".parse().unwrap();
//!     serve(addr, router).await
//! }
//! ```
//!
//! Because the router implements Tower's [`Service`](tower::Service) trait, it
//! works seamlessly with middleware stacks built using `tower::ServiceBuilder`.

use std::collections::HashMap;
use std::convert::Infallible;
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context, Poll};

use bytes::Bytes;
use http_body_util::{combinators::BoxBody as HttpBoxBody, Full};
use hyper::{Method, Request, Response, StatusCode};
use matchit::Router as MatchitRouter;
use tower::Service;

use crate::BoxError;

/// Error type used by boxed bodies produced by the router.
pub type BodyError = hyper::Error;

/// Boxed body type leveraged by Hyperlite handlers and responses.
pub type BoxBody = HttpBoxBody<Bytes, BodyError>;

/// Shared handler type used by the router.
pub type Handler<S> = Arc<
    dyn Fn(
            Request<BoxBody>,
            Arc<S>,
        ) -> Pin<
            Box<dyn Future<Output = Result<Response<Full<Bytes>>, BoxError>> + Send + 'static>,
        > + Send
        + Sync
        + 'static,
>;

/// Wrapper for path parameters captured during routing.
#[derive(Clone, Debug, Default)]
pub struct PathParams(pub HashMap<String, String>);

#[derive(Clone)]
struct Route<S>
where
    S: Clone + Send + Sync + 'static,
{
    method: Method,
    handler: Handler<S>,
}

/// Hyperlite router built on top of `matchit` and the Tower `Service` trait.
pub struct Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    routes: MatchitRouter<Vec<Route<S>>>,
    state: Arc<S>,
    // Keep a list of registered pattern strings to allow a lightweight fallback
    // parameter extraction in environments where `matchit` param parsing
    // doesn't behave as expected in tests.
    registered: Vec<String>,
}

impl<S> Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    /// Creates a new router instance with the provided application state.
    pub fn new(state: S) -> Self {
        Self {
            routes: MatchitRouter::new(),
            state: Arc::new(state),
            registered: Vec::new(),
        }
    }

    /// Registers a route for the given path and HTTP method.
    pub fn route(mut self, path: &str, method: Method, handler: Handler<S>) -> Self {
        // DEBUG: print registered route paths during tests
        println!("[router debug] registering route '{}', method={}", path, method);
        let _ = self.routes.insert(path, Vec::new());
        // track the registered pattern for fallback matching
        if !self.registered.contains(&path.to_string()) {
            self.registered.push(path.to_string());
        }
        if let Ok(matched) = self.routes.at_mut(path) {
            if let Some(existing) = matched
                .value
                .iter_mut()
                .find(|route| route.method == method)
            {
                #[cfg(feature = "tracing")]
                tracing::warn!(%path, %method, "overwriting existing route handler");
                existing.handler = handler;
            } else {
                matched.value.push(Route { method, handler });
            }
        }
        self
    }
}

impl<S> Clone for Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    fn clone(&self) -> Self {
        Self {
            routes: self.routes.clone(),
            state: self.state.clone(),
            registered: self.registered.clone(),
        }
    }
}

impl<S> Service<Request<BoxBody>> for Router<S>
where
    S: Clone + Send + Sync + 'static,
{
    type Response = Response<Full<Bytes>>;
    type Error = Infallible;
    type Future =
        Pin<Box<dyn Future<Output = Result<Self::Response, Self::Error>> + Send + 'static>>;

    fn poll_ready(&mut self, _cx: &mut Context<'_>) -> Poll<Result<(), Self::Error>> {
        Poll::Ready(Ok(()))
    }

    fn call(&mut self, req: Request<BoxBody>) -> Self::Future {
        let method = req.method().clone();
        let path = req.uri().path().to_string();
        let state = self.state.clone();

        let mut allowed_methods = None;
        let mut params_map: Option<PathParams> = None;
        let handler = match self.routes.at(path.as_str()) {
            Ok(matched) => {
                params_map = Some(PathParams(
                    matched
                        .params
                        .iter()
                        .map(|(key, value)| (key.to_string(), value.to_string()))
                        .collect(),
                ));
                allowed_methods = Some(
                    matched
                        .value
                        .iter()
                        .map(|route| route.method.clone())
                        .collect::<Vec<_>>(),
                );

                matched
                    .value
                    .iter()
                    .find(|route| route.method == method)
                    .cloned()
            }
            Err(_) => None,
        };

        // DEBUG: print matched params when present to help diagnose path param issues in tests
        if let Some(ref p) = params_map {
            // print to stdout during tests
            println!("[router debug] path='{}' params={:?}", path, p);
        }

    // capture registered patterns for the async handler
    let registered = self.registered.clone();

    Box::pin(async move {
            // If matchit provided a handler, use it. If params were not captured
            // (empty), attempt a simple fallback pattern match against the
            // registered patterns to extract parameters.
            let response = match handler {
                Some(route) => {
                    let mut req = req;
                    // if matchit didn't populate params try a simple fallback
                    if params_map.as_ref().map(|p| p.0.is_empty()).unwrap_or(true) {
                        println!("[router debug] fallback patterns = {:?}", registered);
                        for pattern in &registered {
                            println!("[router debug] trying pattern '{}' against path '{}'", pattern, path);
                            if let Some(map) = try_extract_params(pattern, &path) {
                                println!("[router debug] pattern '{}' matched with params {:?}", pattern, map);
                                if !map.is_empty() {
                                    req.extensions_mut().insert(PathParams(map));
                                    break;
                                }
                            }
                        }
                    } else if let Some(path_params) = params_map {
                        if !path_params.0.is_empty() {
                            req.extensions_mut().insert(path_params);
                        }
                    }
                    req.extensions_mut().insert(state.clone());
                    match (route.handler)(req, state).await {
                        Ok(response) => response,
                        Err(err) => error_response(err),
                    }
                }
                None => match allowed_methods {
                    Some(methods) => method_not_allowed_response(methods),
                    None => not_found_response(),
                },
            };

            Ok(response)
        })
    }
}

// Naive parameter extractor: matches patterns like `/users/:id` against a path
// `/users/42` and returns a map of { "id": "42" } on success.
fn try_extract_params(pattern: &str, path: &str) -> Option<std::collections::HashMap<String, String>> {
    use std::collections::HashMap;
    let pat_parts: Vec<&str> = pattern.split('/').filter(|s| !s.is_empty()).collect();
    let path_parts: Vec<&str> = path.split('/').filter(|s| !s.is_empty()).collect();
    if pat_parts.len() != path_parts.len() {
        return None;
    }
    let mut map = HashMap::new();
    for (p_seg, a_seg) in pat_parts.iter().zip(path_parts.iter()) {
        if p_seg.starts_with(':') {
            let key = p_seg.trim_start_matches(':').to_string();
            map.insert(key, a_seg.to_string());
        } else if p_seg != a_seg {
            // debug mismatch
            println!("[router debug] pattern segment '{}' did not match path segment '{}'", p_seg, a_seg);
            return None;
        }
    }
    Some(map)
}

fn not_found_response() -> Response<Full<Bytes>> {
    match serde_json::to_vec(&serde_json::json!({
        "error": {
            "code": "NOT_FOUND",
            "message": "Route not found",
        }
    })) {
        Ok(body) => Response::builder()
            .status(StatusCode::NOT_FOUND)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::from(Bytes::from(body)))
            .unwrap_or_else(|_| fallback_text_response(StatusCode::NOT_FOUND)),
        Err(_) => fallback_text_response(StatusCode::NOT_FOUND),
    }
}

fn method_not_allowed_response(methods: Vec<Method>) -> Response<Full<Bytes>> {
    let allow_header = methods
        .iter()
        .map(Method::as_str)
        .collect::<Vec<_>>()
        .join(", ");

    let body = serde_json::json!({
        "error": {
            "code": "METHOD_NOT_ALLOWED",
            "message": "The requested method is not allowed for this path",
        }
    });

    match serde_json::to_vec(&body) {
        Ok(bytes) => Response::builder()
            .status(StatusCode::METHOD_NOT_ALLOWED)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .header(hyper::header::ALLOW, allow_header)
            .body(Full::from(Bytes::from(bytes)))
            .unwrap_or_else(|_| fallback_text_response(StatusCode::METHOD_NOT_ALLOWED)),
        Err(_) => fallback_text_response(StatusCode::METHOD_NOT_ALLOWED),
    }
}

fn error_response(err: BoxError) -> Response<Full<Bytes>> {
    #[cfg(feature = "tracing")]
    {
        tracing::error!(error = ?err, "handler error");
    }

    #[cfg(not(feature = "tracing"))]
    let _ = &err;

    match serde_json::to_vec(&serde_json::json!({
        "error": {
            "code": "INTERNAL_ERROR",
            "message": "An internal error occurred",
        }
    })) {
        Ok(body) => Response::builder()
            .status(StatusCode::INTERNAL_SERVER_ERROR)
            .header(hyper::header::CONTENT_TYPE, "application/json")
            .body(Full::from(Bytes::from(body)))
            .unwrap_or_else(|_| fallback_text_response(StatusCode::INTERNAL_SERVER_ERROR)),
        Err(_) => fallback_text_response(StatusCode::INTERNAL_SERVER_ERROR),
    }
}

fn fallback_text_response(status: StatusCode) -> Response<Full<Bytes>> {
    Response::builder()
        .status(status)
        .header(hyper::header::CONTENT_TYPE, "text/plain; charset=utf-8")
        .body(Full::from(Bytes::from_static(b"internal server error")))
        .expect("static response")
}
