//! Raw text dropped in for an LLM to fold into recipes later: links, notes,
//! half-thoughts. Nothing is parsed here. Whoever folds a note in deletes it.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get},
    Json, Router,
};
use redis::AsyncCommands;
use serde::{Deserialize, Serialize};

use super::{invalid, load_all, now_ms, Food, FoodResult};

const INBOX_KEY: &str = "food:inbox";
const INBOX_NEXT_ID_KEY: &str = "food:inbox:next_id";

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct NewNote {
    text: String,
}

#[derive(Serialize, Deserialize)]
struct Note {
    id: u64,
    text: String,
    created_ms: i64,
}

async fn list(State(mut food): State<Food>) -> FoodResult<Json<Vec<Note>>> {
    let mut notes: Vec<Note> = load_all(&mut food.conn, INBOX_KEY).await?;
    notes.sort_by_key(|note| note.id);
    Ok(Json(notes))
}

async fn add(
    State(mut food): State<Food>,
    Json(NewNote { text }): Json<NewNote>,
) -> FoodResult<impl IntoResponse> {
    if text.trim().is_empty() {
        return invalid("text must not be empty");
    }
    let id: u64 = food.conn.incr(INBOX_NEXT_ID_KEY, 1).await?;
    let note = Note {
        id,
        text,
        created_ms: now_ms(),
    };
    let _: i64 = food
        .conn
        .hset(INBOX_KEY, id, serde_json::to_string(&note)?)
        .await?;
    Ok((StatusCode::CREATED, Json(note)))
}

async fn remove(State(mut food): State<Food>, Path(id): Path<u64>) -> FoodResult<StatusCode> {
    let _: i64 = food.conn.hdel(INBOX_KEY, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn routes() -> Router<Food> {
    Router::new()
        .route("/api/food/inbox", get(list).post(add))
        .route("/api/food/inbox/:id", delete(remove))
}
