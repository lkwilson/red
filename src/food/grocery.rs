//! The strict half of `food`: a catalogue of exact King Soopers products and a
//! grocery list whose lines point into it.
//!
//! A product remembers the ingredient names it covers, and a name belongs to at
//! most one product. That is how "yellow onion" in any recipe becomes the same
//! item on the shelf. A name no product covers stays on the list with no `upc`
//! until someone picks one.

use axum::{
    extract::{Path, State},
    http::StatusCode,
    response::IntoResponse,
    routing::{delete, get, patch, put},
    Json, Router,
};
use redis::{aio::ConnectionManager, AsyncCommands};
use serde::{Deserialize, Serialize};

use super::{invalid, load_all, Food, FoodError, FoodResult};

const PRODUCTS_KEY: &str = "food:products";
const GROCERY_KEY: &str = "food:grocery";
const GROCERY_NEXT_ID_KEY: &str = "food:grocery:next_id";

/// Everything about a product except its key.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
#[serde(deny_unknown_fields)]
struct ProductInput {
    brand: String,
    description: String,
    size: String,
    #[serde(default)]
    aisle: Option<String>,
    #[serde(default)]
    url: Option<String>,
    /// Ingredient names this product is the pick for, normalized.
    #[serde(default)]
    ingredients: Vec<String>,
    /// Someone thinks this pick or its details are wrong and wants it looked at.
    #[serde(default)]
    flagged: bool,
    /// Free text about the product, such as why it was flagged.
    #[serde(default)]
    comment: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Product {
    /// Kroger's 13-digit id, as in the last part of a kingsoopers.com/p/ link.
    upc: String,
    brand: String,
    description: String,
    size: String,
    aisle: Option<String>,
    url: Option<String>,
    ingredients: Vec<String>,
    #[serde(default)]
    flagged: bool,
    #[serde(default)]
    comment: Option<String>,
}

/// Why a line is on the list. The amount is what a recipe calls for, which is
/// not the number of packages to buy.
#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Need {
    recipe_id: Option<String>,
    quantity: Option<f64>,
    unit: Option<String>,
    note: Option<String>,
}

#[derive(Serialize, Deserialize, Clone, Debug, PartialEq)]
struct Line {
    id: u64,
    name: String,
    upc: Option<String>,
    /// Packages to buy.
    count: u32,
    needs: Vec<Need>,
    checked: bool,
}

#[derive(Serialize)]
struct LineView {
    #[serde(flatten)]
    line: Line,
    product: Option<Product>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct AddLine {
    #[serde(default)]
    name: Option<String>,
    #[serde(default)]
    upc: Option<String>,
    #[serde(default = "one")]
    count: u32,
    #[serde(default)]
    recipe_id: Option<String>,
    #[serde(default)]
    quantity: Option<f64>,
    #[serde(default)]
    unit: Option<String>,
    #[serde(default)]
    note: Option<String>,
}

fn one() -> u32 {
    1
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PatchLine {
    #[serde(default)]
    count: Option<u32>,
    #[serde(default)]
    checked: Option<bool>,
    #[serde(default)]
    upc: Option<String>,
}

// --- Rules (no I/O) ---

fn normalize(name: &str) -> String {
    name.split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn validate_count(count: u32) -> FoodResult<()> {
    if (1..=99).contains(&count) {
        Ok(())
    } else {
        invalid("count is packages to buy, from 1 to 99")
    }
}

fn validate_product(upc: String, input: ProductInput) -> FoodResult<Product> {
    if upc.len() != 13 || !upc.bytes().all(|b| b.is_ascii_digit()) {
        return invalid("upc must be the 13 digits at the end of the King Soopers product link");
    }
    if input.description.trim().is_empty() || input.size.trim().is_empty() {
        return invalid("description and size are required, as King Soopers lists them");
    }
    if input
        .url
        .as_ref()
        .is_some_and(|url| !url.starts_with("https://www.kingsoopers.com/"))
    {
        return invalid("url must start with https://www.kingsoopers.com/");
    }
    let mut ingredients: Vec<String> = input
        .ingredients
        .iter()
        .map(|name| normalize(name))
        .filter(|name| !name.is_empty())
        .collect();
    ingredients.sort();
    ingredients.dedup();
    Ok(Product {
        upc,
        brand: input.brand,
        description: input.description,
        size: input.size,
        aisle: input.aisle,
        url: input.url,
        ingredients,
        flagged: input.flagged,
        comment: input.comment.filter(|text| !text.trim().is_empty()),
    })
}

/// Everything the grocery endpoints change, loaded and saved together.
#[derive(Default)]
struct Shop {
    products: Vec<Product>,
    lines: Vec<Line>,
}

impl Shop {
    fn product(&self, upc: &str) -> Option<&Product> {
        self.products.iter().find(|p| p.upc == upc)
    }

    fn product_for(&self, name: &str) -> Option<&Product> {
        let name = normalize(name);
        self.products.iter().find(|p| p.ingredients.contains(&name))
    }

    /// Adds or replaces a product. Names it claims are taken from any other.
    fn put_product(&mut self, product: Product) {
        self.products.retain(|p| p.upc != product.upc);
        for other in &mut self.products {
            other
                .ingredients
                .retain(|name| !product.ingredients.contains(name));
        }
        self.products.push(product);
        self.settle();
    }

    fn add(&mut self, id: u64, input: AddLine) -> FoodResult<()> {
        validate_count(input.count)?;
        if input.quantity.is_some_and(|q| !q.is_finite() || q <= 0.0) {
            return invalid("quantity must be positive; omit it if unknown");
        }
        let name = input.name.filter(|name| !name.trim().is_empty());
        let product = match (&input.upc, &name) {
            (Some(upc), _) => match self.product(upc) {
                Some(product) => Some(product),
                None => {
                    return invalid(format!(
                        "no saved product {upc}; PUT /api/food/products/{upc} first"
                    ))
                }
            },
            (None, Some(name)) => self.product_for(name),
            (None, None) => return invalid("a line needs a name or a upc"),
        };
        let upc = product.map(|p| p.upc.clone());
        let name = name
            .or_else(|| product.map(|p| p.description.clone()))
            .unwrap_or_default();
        let need = Need {
            recipe_id: input.recipe_id,
            quantity: input.quantity,
            unit: input.unit,
            note: input.note,
        };
        let empty = need.recipe_id.is_none()
            && need.quantity.is_none()
            && need.unit.is_none()
            && need.note.is_none();
        self.lines.push(Line {
            id,
            name,
            upc,
            count: input.count,
            needs: if empty { vec![] } else { vec![need] },
            checked: false,
        });
        self.settle();
        Ok(())
    }

    fn patch(&mut self, id: u64, change: PatchLine) -> FoodResult<()> {
        let Some(index) = self.lines.iter().position(|line| line.id == id) else {
            return Err(FoodError::NotFound);
        };
        if let Some(count) = change.count {
            validate_count(count)?;
            self.lines[index].count = count;
        }
        if let Some(checked) = change.checked {
            self.lines[index].checked = checked;
        }
        if let Some(upc) = change.upc {
            let Some(mut product) = self.product(&upc).cloned() else {
                return invalid(format!("no saved product {upc}"));
            };
            // Picking a product for a name makes it the pick from now on.
            let name = normalize(&self.lines[index].name);
            if name != normalize(&product.description) && !product.ingredients.contains(&name) {
                product.ingredients.push(name);
            }
            self.lines[index].upc = Some(upc);
            self.put_product(product);
        }
        Ok(())
    }

    /// Matches open lines to products, then folds open lines for the same thing
    /// into the oldest. `count` is the larger of the two, not the sum: two
    /// recipes that each want a spoon of cumin still need one jar.
    fn settle(&mut self) {
        let mut settled: Vec<Line> = Vec::new();
        for mut line in std::mem::take(&mut self.lines) {
            if line.upc.is_none() {
                line.upc = self.product_for(&line.name).map(|p| p.upc.clone());
            }
            let twin = settled.iter_mut().find(|other| {
                !line.checked
                    && !other.checked
                    && match (&line.upc, &other.upc) {
                        (Some(a), Some(b)) => a == b,
                        (None, None) => normalize(&line.name) == normalize(&other.name),
                        _ => false,
                    }
            });
            match twin {
                Some(other) => {
                    other.count = other.count.max(line.count);
                    other.needs.append(&mut line.needs);
                }
                None => settled.push(line),
            }
        }
        self.lines = settled;
    }

    fn view(self) -> Vec<LineView> {
        let products = self.products;
        self.lines
            .into_iter()
            .map(|line| LineView {
                product: products
                    .iter()
                    .find(|p| Some(&p.upc) == line.upc.as_ref())
                    .cloned(),
                line,
            })
            .collect()
    }

    async fn load(conn: &mut ConnectionManager) -> FoodResult<Self> {
        let mut shop = Self {
            products: load_all(conn, PRODUCTS_KEY).await?,
            lines: load_all(conn, GROCERY_KEY).await?,
        };
        shop.products.sort_by_key(|p| p.description.to_lowercase());
        shop.lines.sort_by_key(|line| line.id);
        Ok(shop)
    }

    /// Writes both hashes in one MULTI, so readers never see half a change.
    async fn save(&self, conn: &mut ConnectionManager) -> FoodResult<()> {
        let mut pipe = redis::pipe();
        pipe.atomic().del(PRODUCTS_KEY).del(GROCERY_KEY);
        for product in &self.products {
            pipe.hset(PRODUCTS_KEY, &product.upc, serde_json::to_string(product)?);
        }
        for line in &self.lines {
            pipe.hset(GROCERY_KEY, line.id, serde_json::to_string(line)?);
        }
        let _: () = pipe.query_async(conn).await?;
        Ok(())
    }
}

// --- Handlers ---

async fn list_products(State(mut food): State<Food>) -> FoodResult<Json<Vec<Product>>> {
    Ok(Json(Shop::load(&mut food.conn).await?.products))
}

async fn put_product(
    State(mut food): State<Food>,
    Path(upc): Path<String>,
    Json(input): Json<ProductInput>,
) -> FoodResult<Json<Product>> {
    let product = validate_product(upc, input)?;
    let _guard = food.write.lock().await;
    let mut shop = Shop::load(&mut food.conn).await?;
    shop.put_product(product.clone());
    shop.save(&mut food.conn).await?;
    Ok(Json(product))
}

async fn delete_product(
    State(mut food): State<Food>,
    Path(upc): Path<String>,
) -> FoodResult<StatusCode> {
    let _guard = food.write.lock().await;
    let mut shop = Shop::load(&mut food.conn).await?;
    if shop.lines.iter().any(|l| l.upc.as_ref() == Some(&upc)) {
        return Err(FoodError::Conflict(
            "this product is on the grocery list; remove that line first".to_string(),
        ));
    }
    shop.products.retain(|p| p.upc != upc);
    shop.save(&mut food.conn).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn list_grocery(State(mut food): State<Food>) -> FoodResult<Json<Vec<LineView>>> {
    Ok(Json(Shop::load(&mut food.conn).await?.view()))
}

/// Adds every line or, if one is invalid, none. Returns the whole list, because
/// new lines may have been folded into old ones.
async fn add_grocery(
    State(mut food): State<Food>,
    Json(inputs): Json<Vec<AddLine>>,
) -> FoodResult<impl IntoResponse> {
    let _guard = food.write.lock().await;
    let mut shop = Shop::load(&mut food.conn).await?;
    let count = inputs.len() as u64;
    let last: u64 = food.conn.incr(GROCERY_NEXT_ID_KEY, count).await?;
    for (id, input) in (last - count + 1..).zip(inputs) {
        shop.add(id, input)?;
    }
    shop.save(&mut food.conn).await?;
    Ok((StatusCode::CREATED, Json(shop.view())))
}

async fn patch_grocery(
    State(mut food): State<Food>,
    Path(id): Path<u64>,
    Json(change): Json<PatchLine>,
) -> FoodResult<Json<Vec<LineView>>> {
    let _guard = food.write.lock().await;
    let mut shop = Shop::load(&mut food.conn).await?;
    shop.patch(id, change)?;
    shop.save(&mut food.conn).await?;
    Ok(Json(shop.view()))
}

async fn delete_grocery(
    State(mut food): State<Food>,
    Path(id): Path<u64>,
) -> FoodResult<StatusCode> {
    let _guard = food.write.lock().await;
    let _: i64 = food.conn.hdel(GROCERY_KEY, id).await?;
    Ok(StatusCode::NO_CONTENT)
}

async fn clear_checked(State(mut food): State<Food>) -> FoodResult<StatusCode> {
    let _guard = food.write.lock().await;
    let mut shop = Shop::load(&mut food.conn).await?;
    shop.lines.retain(|line| !line.checked);
    shop.save(&mut food.conn).await?;
    Ok(StatusCode::NO_CONTENT)
}

pub(super) fn routes() -> Router<Food> {
    Router::new()
        .route("/api/food/products", get(list_products))
        .route(
            "/api/food/products/:upc",
            put(put_product).delete(delete_product),
        )
        .route("/api/food/grocery", get(list_grocery).post(add_grocery))
        .route("/api/food/grocery/checked", delete(clear_checked))
        .route(
            "/api/food/grocery/:id",
            patch(patch_grocery).delete(delete_grocery),
        )
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const ONION: &str = "0000000004093";
    const ORGANIC_ONION: &str = "0000000094093";

    fn product(upc: &str, names: &[&str]) -> Product {
        Product {
            upc: upc.into(),
            brand: "Kroger".into(),
            description: format!("Item {upc}"),
            size: "1 ct".into(),
            aisle: None,
            url: None,
            ingredients: names.iter().map(|n| n.to_string()).collect(),
            flagged: false,
            comment: None,
        }
    }

    fn add(shop: &mut Shop, id: u64, value: serde_json::Value) -> FoodResult<()> {
        shop.add(id, serde_json::from_value(value)?)
    }

    fn pick(upc: &str) -> PatchLine {
        PatchLine {
            count: None,
            checked: None,
            upc: Some(upc.into()),
        }
    }

    #[test]
    fn two_recipes_share_one_line_for_one_product() -> FoodResult<()> {
        let mut shop = Shop::default();
        shop.put_product(product(ONION, &["yellow onion", "onion"]));
        add(
            &mut shop,
            1,
            json!({ "name": "Yellow  Onion", "recipe_id": "chili", "quantity": 1 }),
        )?;
        add(
            &mut shop,
            2,
            json!({ "name": "onion", "recipe_id": "soup", "quantity": 2, "count": 3 }),
        )?;
        assert_eq!(shop.lines.len(), 1);
        assert_eq!(shop.lines[0].id, 1);
        assert_eq!(shop.lines[0].count, 3);
        assert_eq!(shop.lines[0].needs.len(), 2);
        Ok(())
    }

    #[test]
    fn picking_a_product_is_remembered_and_folds_lines() -> FoodResult<()> {
        let mut shop = Shop::default();
        shop.put_product(product(ONION, &["onion"]));
        add(&mut shop, 1, json!({ "name": "onion" }))?;
        add(&mut shop, 2, json!({ "name": "Yellow onion" }))?;
        assert_eq!(shop.lines[1].upc, None);
        shop.patch(2, pick(ONION))?;
        assert_eq!(shop.lines.len(), 1);
        assert!(shop.product_for("yellow ONION").is_some());
        Ok(())
    }

    #[test]
    fn a_name_belongs_to_one_product() -> FoodResult<()> {
        let mut shop = Shop::default();
        shop.put_product(product(ONION, &["onion"]));
        shop.put_product(product(ORGANIC_ONION, &[]));
        add(&mut shop, 1, json!({ "name": "onion" }))?;
        shop.patch(1, pick(ORGANIC_ONION))?;
        assert_eq!(shop.lines[0].upc.as_deref(), Some(ORGANIC_ONION));
        assert_eq!(
            shop.product_for("onion").map(|p| p.upc.as_str()),
            Some(ORGANIC_ONION)
        );
        Ok(())
    }

    #[test]
    fn saving_a_product_matches_lines_already_waiting() -> FoodResult<()> {
        let mut shop = Shop::default();
        add(&mut shop, 1, json!({ "name": "onion" }))?;
        shop.put_product(product(ONION, &["onion"]));
        assert_eq!(shop.lines[0].upc.as_deref(), Some(ONION));
        Ok(())
    }

    #[test]
    fn checked_lines_are_left_alone() -> FoodResult<()> {
        let mut shop = Shop::default();
        add(&mut shop, 1, json!({ "name": "onion" }))?;
        shop.lines[0].checked = true;
        add(&mut shop, 2, json!({ "name": "onion" }))?;
        assert_eq!(shop.lines.len(), 2);
        Ok(())
    }

    #[test]
    fn bad_input_is_rejected() {
        let mut shop = Shop::default();
        for bad in [
            json!({}),
            json!({ "name": " " }),
            json!({ "upc": ONION }),
            json!({ "name": "onion", "count": 0 }),
            json!({ "name": "onion", "quantity": -1 }),
            json!({ "name": "onion", "brand": "typo" }),
        ] {
            assert!(add(&mut shop, 1, bad).is_err());
        }
        let input = |url: Option<&str>| ProductInput {
            brand: "Kroger".into(),
            description: "Onion".into(),
            size: "1 lb".into(),
            aisle: None,
            url: url.map(String::from),
            ingredients: vec![" Onion ".into(), "onion".into()],
            flagged: false,
            comment: None,
        };
        assert!(validate_product("4093".into(), input(None)).is_err());
        assert!(validate_product(ONION.into(), input(Some("https://evil.test/"))).is_err());
        assert_eq!(
            validate_product(ONION.into(), input(None))
                .ok()
                .map(|p| p.ingredients),
            Some(vec!["onion".to_string()])
        );
    }

    #[test]
    fn a_flag_and_comment_are_kept_and_old_products_still_load() -> FoodResult<()> {
        let input: ProductInput = serde_json::from_value(json!({
            "brand": "Kroger",
            "description": "Onion",
            "size": "1 lb",
            "flagged": true,
            "comment": "Wrong aisle",
        }))?;
        let flagged = validate_product(ONION.into(), input)?;
        assert!(flagged.flagged);
        assert_eq!(flagged.comment.as_deref(), Some("Wrong aisle"));

        let blank: ProductInput = serde_json::from_value(json!({
            "brand": "Kroger", "description": "Onion", "size": "1 lb", "comment": " ",
        }))?;
        assert_eq!(validate_product(ONION.into(), blank)?.comment, None);

        // Saved before these fields existed.
        let old: Product = serde_json::from_value(json!({
            "upc": ONION, "brand": "Kroger", "description": "Onion", "size": "1 lb",
            "aisle": null, "url": null, "ingredients": ["onion"],
        }))?;
        assert!(!old.flagged && old.comment.is_none());
        Ok(())
    }
}
