//! Order receipts, for filling in what a parcel record leaves out.
//!
//! mailsift files order confirmations as schema.org `Order` JSON under
//! a receipts directory, separately from the parcels. Dispatch mails
//! often name the order but not what is in it, while the order
//! confirmation lists the items; joining the two on the order number
//! tells us what a parcel contains.

use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use serde_json::Value;
use tracing::warn;

use crate::parcel::{Item, Parcel, name_of, str_field};

/// What a receipt says about an order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptSummary {
    pub merchant: Option<String>,
    pub items: Vec<Item>,
}

/// Receipts indexed by order number.
#[derive(Debug, Clone, Default)]
pub struct Receipts {
    by_order: HashMap<String, ReceiptSummary>,
}

impl Receipts {
    /// Load every receipt under `dir`, however it is laid out.
    ///
    /// As with parcels, a file that fails to parse is logged and
    /// skipped rather than failing the whole load.
    pub fn load(dir: &Path) -> Result<Self> {
        let mut paths = Vec::new();
        collect_json_files(dir, &mut paths)?;
        // Sorted so that which of several receipts for one order wins
        // does not depend on directory order.
        paths.sort();

        let mut receipts = Self::default();
        for path in paths {
            match load_receipt(&path) {
                Ok(Some((order_number, summary))) => receipts.insert(order_number, summary),
                Ok(None) => {}
                Err(e) => warn!(path = %path.display(), error = %e, "skipping unreadable receipt"),
            }
        }
        Ok(receipts)
    }

    /// An order can have several receipts (confirmation, dispatch,
    /// invoice); keep the first that lists any items.
    fn insert(&mut self, order_number: String, summary: ReceiptSummary) {
        match self.by_order.get(&order_number) {
            Some(existing) if !existing.items.is_empty() || summary.items.is_empty() => {}
            _ => {
                self.by_order.insert(order_number, summary);
            }
        }
    }

    pub fn lookup(&self, order_number: &str) -> Option<&ReceiptSummary> {
        self.by_order.get(order_number)
    }

    /// Fill in a parcel's contents and sender from its order's receipt.
    /// What the parcel record says itself always wins.
    pub fn apply(&self, parcel: &mut Parcel) {
        let Some(receipt) = self.lookup(parcel.order_key()) else {
            return;
        };
        if parcel.items.is_empty() {
            parcel.items = receipt.items.clone();
        }
        if parcel.merchant.is_none() {
            parcel.merchant = receipt.merchant.clone();
        }
    }
}

fn collect_json_files(dir: &Path, out: &mut Vec<PathBuf>) -> Result<()> {
    let entries =
        fs::read_dir(dir).with_context(|| format!("reading receipts dir {}", dir.display()))?;
    for entry in entries {
        let entry = entry.with_context(|| format!("iterating receipts dir {}", dir.display()))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .with_context(|| format!("inspecting {}", path.display()))?;
        if file_type.is_dir() {
            collect_json_files(&path, out)?;
        } else if file_type.is_file() && path.extension().is_some_and(|ext| ext == "json") {
            out.push(path);
        }
    }
    Ok(())
}

/// Read one receipt, returning None for one without an order number,
/// which there is nothing to join on.
fn load_receipt(path: &Path) -> Result<Option<(String, ReceiptSummary)>> {
    let body =
        fs::read_to_string(path).with_context(|| format!("reading receipt {}", path.display()))?;
    let raw: Value = serde_json::from_str(&body)
        .with_context(|| format!("parsing receipt {}", path.display()))?;
    let obj = raw
        .as_object()
        .with_context(|| format!("receipt {} is not a JSON object", path.display()))?;
    let Some(order_number) = str_field(obj, "orderNumber") else {
        return Ok(None);
    };
    let items = match obj.get("orderedItem") {
        Some(Value::Array(entries)) => entries.iter().filter_map(ordered_product).collect(),
        Some(entry) => ordered_product(entry).into_iter().collect(),
        None => Vec::new(),
    };
    let merchant = obj
        .get("merchant")
        .or_else(|| obj.get("seller"))
        .and_then(name_of);
    Ok(Some((order_number, ReceiptSummary { merchant, items })))
}

/// The product an `OrderItem` is for. A bare `Product` in place of the
/// `OrderItem` is accepted too.
fn ordered_product(entry: &Value) -> Option<Item> {
    entry
        .get("orderedItem")
        .and_then(Item::from_product)
        .or_else(|| Item::from_product(entry))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn write(dir: &Path, rel: &str, body: &Value) {
        let path = dir.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, serde_json::to_vec(body).unwrap()).unwrap();
    }

    fn names(summary: &ReceiptSummary) -> Vec<&str> {
        summary.items.iter().map(|i| i.name.as_str()).collect()
    }

    fn parcel(value: Value) -> Parcel {
        let tmp = tempfile::tempdir().unwrap();
        let path = tmp.path().join("p.json");
        fs::write(&path, serde_json::to_vec(&value).unwrap()).unwrap();
        Parcel::load(&path).unwrap()
    }

    #[test]
    fn loads_receipts_from_nested_directories() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "2025/amazon-1.json",
            &json!({
                "@type": "Order",
                "merchant": "Amazon",
                "orderNumber": "202-0031191-0905130",
                "orderedItem": [
                    {"@type": "OrderItem", "orderQuantity": 1,
                     "orderedItem": {"@type": "Product", "name": "T Shirt"}},
                    {"@type": "OrderItem", "orderedItem": {"@type": "Product"}},
                    {"@type": "OrderItem",
                     "orderedItem": {"@type": "Product", "name": "Socks"}}
                ],
                "receivedAt": "2025-03-06T01:02:44Z"
            }),
        );
        write(
            tmp.path(),
            "2026/shop.json",
            &json!({
                "@type": "Order",
                "merchant": "Pimoroni",
                "orderNumber": "P-1",
                "orderedItem": {"@type": "OrderItem",
                                "orderedItem": {"@type": "Product", "name": "Pico"}}
            }),
        );
        let receipts = Receipts::load(tmp.path()).unwrap();

        let amazon = receipts.lookup("202-0031191-0905130").unwrap();
        assert_eq!(amazon.merchant.as_deref(), Some("Amazon"));
        assert_eq!(names(amazon), vec!["T Shirt", "Socks"]);
        assert_eq!(names(receipts.lookup("P-1").unwrap()), vec!["Pico"]);
        assert_eq!(receipts.lookup("nope"), None);
    }

    #[test]
    fn a_receipt_without_items_is_still_indexed() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "a.json",
            &json!({"merchant": "Acme", "orderNumber": "A-1"}),
        );
        let receipts = Receipts::load(tmp.path()).unwrap();
        assert_eq!(
            receipts.lookup("A-1"),
            Some(&ReceiptSummary {
                merchant: Some("Acme".into()),
                items: vec![],
            })
        );
    }

    #[test]
    fn a_receipt_with_items_beats_one_without() {
        let tmp = tempfile::tempdir().unwrap();
        write(
            tmp.path(),
            "a.json",
            &json!({"merchant": "Acme", "orderNumber": "A-1"}),
        );
        write(
            tmp.path(),
            "b.json",
            &json!({"merchant": "Acme", "orderNumber": "A-1",
                    "orderedItem": {"orderedItem": {"name": "Widget"}}}),
        );
        write(
            tmp.path(),
            "c.json",
            &json!({"merchant": "Acme", "orderNumber": "A-1"}),
        );
        let receipts = Receipts::load(tmp.path()).unwrap();
        assert_eq!(names(receipts.lookup("A-1").unwrap()), vec!["Widget"]);
    }

    #[test]
    fn unreadable_receipts_are_skipped() {
        let tmp = tempfile::tempdir().unwrap();
        fs::write(tmp.path().join("bad.json"), "{not json").unwrap();
        fs::write(tmp.path().join("list.json"), "[]").unwrap();
        fs::write(tmp.path().join("notes.txt"), "ignore me").unwrap();
        write(tmp.path(), "good.json", &json!({"orderNumber": "G-1"}));
        let receipts = Receipts::load(tmp.path()).unwrap();
        assert_eq!(receipts.by_order.len(), 1);
        assert!(receipts.lookup("G-1").is_some());
    }

    #[test]
    fn missing_dir_is_an_error() {
        assert!(Receipts::load(Path::new("/nonexistent/receipts")).is_err());
    }

    fn receipts_with(order_number: &str) -> Receipts {
        let mut receipts = Receipts::default();
        receipts.insert(
            order_number.into(),
            ReceiptSummary {
                merchant: Some("Amazon".into()),
                items: vec![Item {
                    name: "T Shirt".into(),
                    url: None,
                    image: None,
                }],
            },
        );
        receipts
    }

    #[test]
    fn apply_joins_on_the_order_number() {
        let mut p = parcel(json!({"trackingNumber": "TQ1", "orderNumber": "ORD-1"}));
        receipts_with("ORD-1").apply(&mut p);
        assert_eq!(p.merchant.as_deref(), Some("Amazon"));
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].name, "T Shirt");
    }

    #[test]
    fn apply_joins_on_the_tracking_number_without_an_order_number() {
        let mut p = parcel(json!({
            "trackingNumber": "202-0031191-0905130",
            "provider": {"@id": "amazon-uk", "name": "Amazon"}
        }));
        receipts_with("202-0031191-0905130").apply(&mut p);
        assert_eq!(p.items[0].name, "T Shirt");
    }

    #[test]
    fn apply_keeps_what_the_parcel_already_says() {
        let mut p = parcel(json!({
            "trackingNumber": "TQ1",
            "orderNumber": "ORD-1",
            "merchant": "Seller",
            "itemShipped": {"name": "Hat"}
        }));
        receipts_with("ORD-1").apply(&mut p);
        assert_eq!(p.merchant.as_deref(), Some("Seller"));
        assert_eq!(p.items.len(), 1);
        assert_eq!(p.items[0].name, "Hat");
    }

    #[test]
    fn apply_leaves_an_unmatched_parcel_alone() {
        let mut p = parcel(json!({"trackingNumber": "TQ1", "orderNumber": "ORD-2"}));
        receipts_with("ORD-1").apply(&mut p);
        assert_eq!(p.merchant, None);
        assert_eq!(p.items, vec![]);
    }
}
