//! food — the `/api/food/*` scope behind the `food` UI and any agent that keeps
//! it up to date. Single household, no auth (LAN-only, like the other scopes).
//!
//! Two halves with opposite rules. Recipes are open JSON documents: only `title`
//! is required and unknown fields are kept, so a recipe can hold whatever it
//! needs. The grocery side (`grocery.rs`) is strict: a line points at one exact
//! King Soopers product. Nothing here talks to King Soopers: whoever plans the
//! shop looks products up and saves them.
//!
//! `inbox.rs` holds raw text waiting for an LLM to fold in.
//!
//! Redis keys (namespace `food:`): `food:recipes` (hash `id -> document`),
//! `food:products` (hash `upc -> product`), `food:grocery` (hash `id -> line`),
//! `food:inbox` (hash `id -> note`), and `food:{grocery,inbox}:next_id` (counters).

mod grocery;
mod inbox;

use anyhow::Result;
use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::{IntoResponse, Response},
    routing::{get, post},
    Json, Router,
};
use redis::aio::ConnectionManager;
use redis::AsyncCommands;
use serde::de::DeserializeOwned;
use serde_json::{json, Map, Value};
use std::collections::HashMap;
use std::sync::Arc;
use tokio::sync::Mutex;
use tracing::warn;

const RECIPES_KEY: &str = "food:recipes";

/// Same env contract as the other redis-backed scopes.
fn redis_url() -> String {
    let host = std::env::var("REDIS_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
    let port = std::env::var("REDIS_PORT").unwrap_or_else(|_| "6379".to_string());
    format!("redis://{host}:{port}")
}

#[derive(Clone)]
struct Food {
    conn: ConnectionManager,
    /// Held across every read-modify-write. red runs as a single replica, so this
    /// is enough to keep an agent and a person from losing each other's edits.
    write: Arc<Mutex<()>>,
}

// --- Errors ---

#[derive(Debug)]
enum FoodError {
    Invalid(String),
    NotFound,
    Conflict(String),
    Store(anyhow::Error),
}

impl From<redis::RedisError> for FoodError {
    fn from(err: redis::RedisError) -> Self {
        Self::Store(err.into())
    }
}

impl From<serde_json::Error> for FoodError {
    fn from(err: serde_json::Error) -> Self {
        Self::Store(err.into())
    }
}

impl IntoResponse for FoodError {
    fn into_response(self) -> Response {
        let (status, message) = match self {
            Self::Invalid(message) => (StatusCode::UNPROCESSABLE_ENTITY, message),
            Self::NotFound => (StatusCode::NOT_FOUND, "not found".to_string()),
            Self::Conflict(message) => (StatusCode::CONFLICT, message),
            Self::Store(err) => {
                warn!("food store failed: {err:#}");
                (StatusCode::BAD_GATEWAY, "food store failed".to_string())
            }
        };
        (status, Json(json!({ "error": message }))).into_response()
    }
}

type FoodResult<T> = std::result::Result<T, FoodError>;

fn invalid<T>(message: impl Into<String>) -> FoodResult<T> {
    Err(FoodError::Invalid(message.into()))
}

async fn load_all<T: DeserializeOwned>(
    conn: &mut ConnectionManager,
    key: &str,
) -> FoodResult<Vec<T>> {
    let raw: HashMap<String, String> = conn.hgetall(key).await?;
    raw.values()
        .map(|v| serde_json::from_str(v).map_err(FoodError::from))
        .collect()
}

fn now_ms() -> i64 {
    chrono::Utc::now().timestamp_millis()
}

// --- Recipes ---

type Document = Map<String, Value>;

/// Fields the server owns. Ignored on write, so a GET can be edited and sent back.
const SERVER_FIELDS: [&str; 3] = ["id", "created_ms", "updated_ms"];

fn title(doc: &Document) -> &str {
    doc.get("title").and_then(Value::as_str).unwrap_or_default()
}

fn validate_recipe(doc: &Document) -> FoodResult<()> {
    if title(doc).trim().is_empty() {
        return invalid("title must be a non-empty string");
    }
    // The UI renders this as a link, so keep javascript: and friends out.
    match doc.get("source_url") {
        None => Ok(()),
        Some(Value::String(url)) if url.starts_with("https://") || url.starts_with("http://") => {
            Ok(())
        }
        Some(_) => invalid("source_url must be an http(s) link"),
    }
}

/// RFC 7396 merge patch: objects merge, null deletes, anything else replaces.
fn merge_patch(target: &mut Document, patch: Document) {
    for (key, value) in patch {
        match value {
            Value::Null => {
                target.remove(&key);
            }
            Value::Object(patch) => {
                let slot = target.entry(key).or_insert(Value::Null);
                if let Value::Object(existing) = slot {
                    merge_patch(existing, patch);
                } else {
                    let mut fresh = Document::new();
                    merge_patch(&mut fresh, patch);
                    *slot = Value::Object(fresh);
                }
            }
            value => {
                target.insert(key, value);
            }
        }
    }
}

/// `original` is the recipe as first published. It can be added later, but once
/// set it never changes, so there is always something to compare against.
fn keep_original(old: &Document, new: &Document) -> FoodResult<()> {
    match old.get("original") {
        Some(original) if new.get("original") != Some(original) => Err(FoodError::Conflict(
            "original can't be changed or removed once set; if it was saved wrong, POST what \
             was wrong to the recipe's corrections"
                .to_string(),
        )),
        _ => Ok(()),
    }
}

/// Appends to one of a recipe's logs, `tunings` or `corrections`. A bare string is
/// shorthand for `{ "text": ... }`.
fn push_entry(doc: &mut Document, log: &str, entry: Value, now: i64) -> FoodResult<()> {
    let mut entry = match entry {
        Value::String(text) if !text.trim().is_empty() => {
            Document::from_iter([("text".to_string(), Value::String(text))])
        }
        Value::Object(entry) if !entry.is_empty() => entry,
        _ => return invalid("an entry is a non-empty string or object"),
    };
    entry.insert("added_ms".to_string(), now.into());
    match doc.entry(log).or_insert_with(|| json!([])) {
        Value::Array(entries) => entries.push(Value::Object(entry)),
        _ => return invalid(format!("this recipe's {log} field is not a list")),
    }
    Ok(())
}

/// Url-safe id from a title. Non-ASCII letters are kept so that a title such as
/// "Phở" still produces an id.
fn slugify(title: &str) -> String {
    let lower = title.to_lowercase();
    lower
        .split(|c: char| !c.is_alphanumeric())
        .filter(|part| !part.is_empty())
        .collect::<Vec<_>>()
        .join("-")
}

async fn load_recipe(conn: &mut ConnectionManager, id: &str) -> FoodResult<Document> {
    let raw: Option<String> = conn.hget(RECIPES_KEY, id).await?;
    Ok(serde_json::from_str(&raw.ok_or(FoodError::NotFound)?)?)
}

async fn save_recipe(
    conn: &mut ConnectionManager,
    id: &str,
    created_ms: Value,
    mut doc: Document,
) -> FoodResult<Json<Document>> {
    validate_recipe(&doc)?;
    doc.insert("id".to_string(), id.into());
    doc.insert("created_ms".to_string(), created_ms);
    doc.insert("updated_ms".to_string(), now_ms().into());
    let _: i64 = conn
        .hset(RECIPES_KEY, id, serde_json::to_string(&doc)?)
        .await?;
    Ok(Json(doc))
}

fn created_ms(doc: &Document) -> Value {
    doc.get("created_ms").cloned().unwrap_or_default()
}

async fn list_recipes(State(mut food): State<Food>) -> FoodResult<Json<Vec<Document>>> {
    let mut recipes: Vec<Document> = load_all(&mut food.conn, RECIPES_KEY).await?;
    recipes.sort_by_key(|doc| title(doc).to_lowercase());
    Ok(Json(recipes))
}

async fn get_recipe(
    State(mut food): State<Food>,
    Path(id): Path<String>,
) -> FoodResult<Json<Document>> {
    Ok(Json(load_recipe(&mut food.conn, &id).await?))
}

async fn create_recipe(
    State(mut food): State<Food>,
    Json(doc): Json<Document>,
) -> FoodResult<impl IntoResponse> {
    validate_recipe(&doc)?;
    let id = slugify(title(&doc));
    if id.is_empty() {
        return invalid("title needs a letter or a number");
    }
    let _guard = food.write.lock().await;
    let exists: bool = food.conn.hexists(RECIPES_KEY, &id).await?;
    if exists {
        return Err(FoodError::Conflict(format!("recipe {id} already exists")));
    }
    let saved = save_recipe(&mut food.conn, &id, now_ms().into(), doc).await?;
    Ok((StatusCode::CREATED, saved))
}

async fn replace_recipe(
    State(mut food): State<Food>,
    Path(id): Path<String>,
    Json(doc): Json<Document>,
) -> FoodResult<Json<Document>> {
    let _guard = food.write.lock().await;
    let old = load_recipe(&mut food.conn, &id).await?;
    keep_original(&old, &doc)?;
    save_recipe(&mut food.conn, &id, created_ms(&old), doc).await
}

async fn patch_recipe(
    State(mut food): State<Food>,
    Path(id): Path<String>,
    Json(mut patch): Json<Document>,
) -> FoodResult<Json<Document>> {
    patch.retain(|key, _| !SERVER_FIELDS.contains(&key.as_str()));
    let _guard = food.write.lock().await;
    let old = load_recipe(&mut food.conn, &id).await?;
    let mut doc = old.clone();
    merge_patch(&mut doc, patch);
    keep_original(&old, &doc)?;
    save_recipe(&mut food.conn, &id, created_ms(&doc), doc).await
}

async fn add_entry(mut food: Food, id: &str, log: &str, entry: Value) -> FoodResult<Response> {
    let _guard = food.write.lock().await;
    let mut doc = load_recipe(&mut food.conn, id).await?;
    push_entry(&mut doc, log, entry, now_ms())?;
    let saved = save_recipe(&mut food.conn, id, created_ms(&doc), doc).await?;
    Ok((StatusCode::CREATED, saved).into_response())
}

async fn add_tuning(
    State(food): State<Food>,
    Path(id): Path<String>,
    Json(entry): Json<Value>,
) -> FoodResult<Response> {
    add_entry(food, &id, "tunings", entry).await
}

/// Fixes to a badly captured `original`, kept beside it.
async fn add_correction(
    State(food): State<Food>,
    Path(id): Path<String>,
    Json(entry): Json<Value>,
) -> FoodResult<Response> {
    add_entry(food, &id, "corrections", entry).await
}

async fn delete_recipe(
    State(mut food): State<Food>,
    Path(id): Path<String>,
) -> FoodResult<StatusCode> {
    let _guard = food.write.lock().await;
    let _: i64 = food.conn.hdel(RECIPES_KEY, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub async fn setup_food(app: Router) -> Result<Router> {
    let client = redis::Client::open(redis_url())?;
    let food = Food {
        conn: ConnectionManager::new(client).await?,
        write: Arc::default(),
    };
    let routes = Router::new()
        .route("/api/food/recipes", get(list_recipes).post(create_recipe))
        .route(
            "/api/food/recipes/:id",
            get(get_recipe)
                .put(replace_recipe)
                .patch(patch_recipe)
                .delete(delete_recipe),
        )
        .route("/api/food/recipes/:id/tunings", post(add_tuning))
        .route("/api/food/recipes/:id/corrections", post(add_correction))
        .merge(grocery::routes())
        .merge(inbox::routes())
        .with_state(food);
    Ok(app.merge(routes))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn doc(value: Value) -> Document {
        value.as_object().cloned().unwrap_or_default()
    }

    #[test]
    fn slugify_makes_url_safe_ids() {
        assert_eq!(slugify("  Mom's Chili (v2)! "), "mom-s-chili-v2");
        assert_eq!(slugify("Phở"), "phở");
        assert_eq!(slugify("!!!"), "");
    }

    #[test]
    fn recipes_need_only_a_title_and_a_safe_link() {
        for good in [
            json!({ "title": "Toast" }),
            json!({ "title": "Toast", "oven": { "f": 425 }, "ingredients": "bread" }),
            json!({ "title": "Toast", "source_url": "https://example.com" }),
        ] {
            assert!(validate_recipe(&doc(good)).is_ok());
        }
        for bad in [
            json!({}),
            json!({ "title": " " }),
            json!({ "title": 7 }),
            json!({ "title": "x", "source_url": "javascript:alert(1)" }),
            json!({ "title": "x", "source_url": ["https://example.com"] }),
        ] {
            assert!(validate_recipe(&doc(bad)).is_err());
        }
    }

    #[test]
    fn patch_merges_objects_replaces_lists_and_deletes_nulls() {
        let mut target = doc(json!({
            "title": "Chili", "notes": "old", "tags": ["a", "b"],
            "oven": { "f": 400, "rack": "middle" }
        }));
        merge_patch(
            &mut target,
            doc(
                json!({ "notes": null, "tags": ["c"], "oven": { "f": 425 }, "new": { "a": 1, "b": null } }),
            ),
        );
        assert_eq!(
            Value::Object(target),
            json!({
                "title": "Chili", "tags": ["c"],
                "oven": { "f": 425, "rack": "middle" }, "new": { "a": 1 }
            })
        );
    }

    #[test]
    fn original_is_write_once() {
        let bare = doc(json!({ "title": "Chili" }));
        let saved = doc(json!({ "title": "Chili", "original": { "salt": "2 tsp" } }));
        let edited = doc(json!({ "title": "Mild chili", "original": { "salt": "2 tsp" } }));
        let altered = doc(json!({ "title": "Chili", "original": { "salt": "1 tsp" } }));
        assert!(keep_original(&bare, &saved).is_ok());
        assert!(keep_original(&saved, &edited).is_ok());
        assert!(keep_original(&saved, &altered).is_err());
        assert!(keep_original(&saved, &bare).is_err());
    }

    #[test]
    fn log_entries_append_and_never_overwrite() {
        let mut target = doc(json!({ "title": "Chili" }));
        assert!(push_entry(&mut target, "tunings", json!("less salt"), 1).is_ok());
        assert!(push_entry(
            &mut target,
            "tunings",
            json!({ "text": "more heat", "by": "L" }),
            2
        )
        .is_ok());
        assert_eq!(
            target.get("tunings"),
            Some(&json!([
                { "text": "less salt", "added_ms": 1 },
                { "text": "more heat", "by": "L", "added_ms": 2 }
            ]))
        );
        assert!(push_entry(&mut target, "tunings", json!(""), 3).is_err());
        let mut odd = doc(json!({ "title": "x", "tunings": "freeform" }));
        assert!(push_entry(&mut odd, "tunings", json!("y"), 1).is_err());
    }
}
