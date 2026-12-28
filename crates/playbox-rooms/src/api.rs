use crate::{Refusal, Rooms};
use axum::{
    extract::{DefaultBodyLimit, Path, Request, State},
    http::{header, StatusCode},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::sync::Arc;

#[derive(Deserialize)]
struct NewRoom {
    id: String,
    name: String,
    hours: u64,
    members: u32,
}

#[derive(Deserialize)]
struct NewLink {
    hours: u64,
    uses: u32,
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let status = match &self {
            Self::Invalid(_) => StatusCode::BAD_REQUEST,
            Self::NotFound => StatusCode::NOT_FOUND,
            Self::Exists | Self::Closed => StatusCode::CONFLICT,
            Self::Full => StatusCode::TOO_MANY_REQUESTS,
            Self::NotReady => StatusCode::SERVICE_UNAVAILABLE,
            Self::Failed(e) => {
                eprintln!("playbox-rooms: {e:#}");
                StatusCode::INTERNAL_SERVER_ERROR
            }
        };
        (status, Json(json!({ "error": self.to_string() }))).into_response()
    }
}

async fn authorize(
    State(want): State<Arc<blake3::Hash>>,
    request: Request,
    next: Next,
) -> Response {
    let allowed = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.strip_prefix("Bearer "))
        .is_some_and(|got| blake3::hash(got.as_bytes()) == *want);
    if allowed {
        next.run(request).await
    } else {
        (
            StatusCode::UNAUTHORIZED,
            Json(json!({ "error": "missing or wrong token" })),
        )
            .into_response()
    }
}

async fn health(State(rooms): State<Arc<Rooms>>) -> Response {
    let (open, waiting) = rooms.counts().await;
    let status = if waiting == 0 {
        StatusCode::OK
    } else {
        StatusCode::SERVICE_UNAVAILABLE
    };
    let body = json!({ "open": open, "waiting": waiting, "receipt_key": rooms.key_hex() });
    (status, Json(body)).into_response()
}

async fn create(
    State(rooms): State<Arc<Rooms>>,
    Json(r): Json<NewRoom>,
) -> Result<(StatusCode, Json<Value>), Refusal> {
    let opened = rooms.create(&r.id, &r.name, r.hours, r.members).await?;
    Ok((StatusCode::CREATED, Json(opened)))
}

async fn show(
    State(rooms): State<Arc<Rooms>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    rooms.show(&id).await.map(Json)
}

async fn link(
    State(rooms): State<Arc<Rooms>>,
    Path(id): Path<String>,
    Json(r): Json<NewLink>,
) -> Result<Json<Value>, Refusal> {
    rooms.link(&id, r.hours, r.uses).await.map(Json)
}

async fn remove(
    State(rooms): State<Arc<Rooms>>,
    Path((id, member)): Path<(String, String)>,
) -> Result<Json<Value>, Refusal> {
    rooms.remove_member(&id, &member).await.map(Json)
}

async fn close(
    State(rooms): State<Arc<Rooms>>,
    Path(id): Path<String>,
) -> Result<Json<Value>, Refusal> {
    rooms.close(&id, "asked").await.map(Json)
}

pub fn router(rooms: Arc<Rooms>, token: String) -> Router {
    let want = Arc::new(blake3::hash(token.as_bytes()));
    Router::new()
        .route("/api/rooms", post(create))
        .route("/api/rooms/{id}", get(show))
        .route("/api/rooms/{id}/links", post(link))
        .route("/api/rooms/{id}/members/{member}/remove", post(remove))
        .route("/api/rooms/{id}/close", post(close))
        .layer(middleware::from_fn_with_state(want, authorize))
        .route("/health", get(health))
        .layer(DefaultBodyLimit::max(16 * 1024))
        .with_state(rooms)
}
