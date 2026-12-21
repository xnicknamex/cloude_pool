//! Server-rendered pages from compile-time templates (`templates/`, askama),
//! which escape every value by default, and the one embedded stylesheet.
//! Pages carry no scripts; the CSP allows styles from this origin only
//! (owner decision, issue #4).

use askama::Template;
use axum::http::{HeaderValue, StatusCode, header};
use axum::response::{IntoResponse, Response};

use super::internal_error;

const STYLESHEET: &str = include_str!("../../static/admin.css");

/// `template` as a page with `status`.
pub(crate) fn render(status: StatusCode, template: &impl Template) -> Response {
    match template.render() {
        Ok(html) => with_type(status, html, "text/html; charset=utf-8"),
        Err(e) => internal_error("rendering a page", &e),
    }
}

/// `GET /static/admin.css`.
pub(crate) async fn stylesheet() -> Response {
    with_type(
        StatusCode::OK,
        STYLESHEET.to_owned(),
        "text/css; charset=utf-8",
    )
}

fn with_type(status: StatusCode, body: String, content_type: &'static str) -> Response {
    let mut response = (status, body).into_response();
    response
        .headers_mut()
        .insert(header::CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}
