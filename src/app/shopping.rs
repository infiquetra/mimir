//! Session-only shopping drafts. Only explicit previews can retain source text.
//! The clipboard daemon supplies catalogue entries, never raw lines.
use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::io::{Read, Write};
use std::path::Path;

use super::state::MarketData;
use crate::daemon::shopping::{
    parse_shopping, ColumnMapping, ExportRow, ShoppingItem, ShoppingPreview, TableFormat,
    MAX_INPUT_BYTES,
};
use crate::esi::models::RegionalOrder;
use crate::industry_dag::make_vs_buy::{station_fill, VwapFill};
use crate::names::{FittingTypes, NameResolver};
use crate::pantry::indexer::{is_available_stock, root_location_id};
use crate::pantry::PantrySnapshot;

struct Book {
    type_id: i64,
    orders: Vec<RegionalOrder>,
    truncated: bool,
    observed: String,
}

#[derive(Default)]
pub struct ShoppingState {
    pub open: bool,
    pub draft: String,
    pub format: TableFormat,
    pub mapping: ColumnMapping,
    pub preview: Option<ShoppingPreview>,
    pub correction: Option<(usize, String)>,
    pub file_path: String,
    pub notice: Option<String>,
    pub approved: bool,
    pub already_shortage: bool,
    pub exclude_unmatched: bool,
    pub station: Option<i64>,
    pub scoop_threshold: f64,
    pub(crate) prices: Vec<Appraisal>,
    books: VecDeque<Book>,
    region: Option<i64>,
    pub stations: BTreeSet<i64>,
    pantry_key: Option<u64>,
    stock: BTreeMap<(i64, i64), i64>,
}

// AppState is debuggable. Keep source rows, file paths and personal data out.
impl std::fmt::Debug for ShoppingState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShoppingState")
            .field("book_count", &self.books.len())
            .finish_non_exhaustive()
    }
}

impl ShoppingState {
    pub(crate) fn book_ids(&self) -> impl Iterator<Item = i64> + '_ {
        self.books.iter().map(|b| b.type_id)
    }

    pub fn invalidate_quotes(&mut self) {
        self.prices.clear();
        self.approved = false;
    }

    pub fn invalidate(&mut self) {
        self.invalidate_quotes();
        self.exclude_unmatched = false;
        self.correction = None;
        self.preview = None;
        self.notice = None;
    }

    pub fn clear_draft(&mut self) {
        self.invalidate();
        self.already_shortage = false;
        self.draft.clear();
        self.file_path.clear();
        self.mapping = ColumnMapping::default();
        self.format = TableFormat::Tsv;
        self.open = false;
    }

    pub fn preview_input(&mut self, resolver: &NameResolver, types: &FittingTypes) {
        self.invalidate();
        match parse_shopping(&self.draft, self.format, self.mapping, |name| {
            resolver.inventory_type(name, types)
        }) {
            Ok(preview) => {
                tracing::debug!(
                    "[MARKET] shopping preview rows={} items={}",
                    preview.rows.len(),
                    preview.items.len()
                );
                self.preview = Some(preview);
            }
            Err(reason) => self.notice = Some(reason.to_string()),
        }
    }

    /// A suggestion can start a new draft only on the user's click. Rebuild
    /// it from merged catalogue items, never the original clipboard columns.
    pub fn review_inventory(
        &mut self,
        items: &[ShoppingItem],
        resolver: &NameResolver,
        types: &FittingTypes,
    ) {
        if !self.draft.is_empty() {
            return;
        }
        self.clear_draft();
        self.open = true;
        let mut draft = String::new();
        for item in items {
            use std::fmt::Write;
            if !crate::daemon::shopping::safe_multibuy_name(&item.name) {
                self.notice = Some("Paste the list directly to review unsupported names.".into());
                return;
            }
            let _ = writeln!(draft, "{} x{}", item.name, item.quantity);
            if draft.len() > MAX_INPUT_BYTES {
                self.notice = Some("Review a smaller list.".into());
                return;
            }
        }
        self.draft = draft;
        self.format = TableFormat::Multibuy;
        self.preview_input(resolver, types);
    }

    pub fn change_region(&mut self, region: i64) {
        if self.region != Some(region) {
            self.region = Some(region);
            self.books.clear();
            self.stations.clear();
            self.station = None;
            self.invalidate_quotes();
        }
    }

    /// Retain the last 32 user-selected items for this region. Never send
    /// clipboard names or quantities to the public order endpoint.
    pub fn record_book(&mut self, data: &MarketData, observed: chrono::DateTime<chrono::Utc>) {
        self.change_region(data.selection.region_id);
        self.invalidate_quotes();
        let type_id = data.selection.type_id;
        self.books.retain(|b| b.type_id != type_id);
        if let Ok(public) = &data.public_orders {
            let orders = public
                .orders
                .iter()
                .filter(|o| o.type_id == type_id && o.location_id > 0)
                .cloned()
                .collect();
            self.books.push_back(Book {
                type_id,
                orders,
                truncated: public.truncated,
                observed: observed.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
            });
            if self.books.len() > 32 {
                self.books.pop_front();
            }
        }
        self.stations = self
            .books
            .iter()
            .flat_map(|b| b.orders.iter().map(|o| o.location_id))
            .collect();
        if self.station.is_none() && self.stations.len() == 1 {
            self.station = self.stations.first().copied();
        }
        tracing::debug!(
            "[MARKET] local shopping books refreshed count={}",
            self.books.len()
        );
    }

    pub fn update_stock(&mut self, pantry: Option<&PantrySnapshot>) {
        let key = pantry.map(|p| p.fingerprint);
        if key == self.pantry_key {
            return;
        }
        self.pantry_key = key;
        self.stock.clear();
        self.invalidate_quotes();
        if let Some(pantry) = pantry {
            let by_item: HashMap<_, _> = pantry.items.iter().map(|i| (i.item_id, i)).collect();
            for item in pantry
                .items
                .iter()
                .filter(|i| i.quantity > 0 && is_available_stock(i))
            {
                let station = root_location_id(item, &by_item);
                let entry = self.stock.entry((station, item.type_id)).or_default();
                *entry = entry.saturating_add(item.quantity);
            }
        }
    }

    pub fn stock_locations(&self) -> impl Iterator<Item = i64> + '_ {
        self.stock.keys().map(|(station, _)| *station)
    }

    pub fn loot_summary(&self, items: &[ShoppingItem], types: &FittingTypes) -> String {
        let mut volume = Some(0.0);
        let (mut buy, mut sell, mut sold_volume) = (0.0, 0.0, 0.0);
        let (mut buy_missing, mut sell_missing) = (0i128, 0i128);
        let mut partial = false;
        for item in items {
            let price = self.appraise(item, types, false);
            volume = volume.zip(price.export.volume_m3).map(|(sum, v)| sum + v);
            if let Some(v) = price.export.volume_m3 {
                sold_volume += v * (price.sell.filled as f64 / item.quantity as f64);
            }
            buy += price.buy.total_cost;
            sell += price.sell.total_cost;
            buy_missing += i128::from(price.buy.wanted - price.buy.filled);
            sell_missing += i128::from(price.sell.wanted - price.sell.filled);
            partial |= price.truncated;
        }
        let quote = |amount: f64| {
            if amount.is_finite() && amount > 0.0 {
                crate::ui::widgets::format_isk(amount)
            } else {
                "—".into()
            }
        };
        let density = sell / sold_volume;
        let scoop = if density.is_finite() && sold_volume > 0.0 && volume.is_some() {
            let action = if density >= self.scoop_threshold {
                "Scoop"
            } else {
                "Leave"
            };
            format!(" · {action} {density:.2} ISK/m³")
        } else {
            String::new()
        };
        let size = volume
            .filter(|n| n.is_finite())
            .map_or_else(|| "Volume unknown".into(), |v| format!("{v:.2} m³"));
        let label = if partial || buy_missing > 0 || sell_missing > 0 {
            "Subtotals"
        } else {
            "Totals"
        };
        format!("{size} · {label} · Buy {} ({buy_missing} unfilled) · Sell {} ({sell_missing} unfilled){scoop}",quote(buy),quote(sell))
    }

    /// Appraise the whole inventory when scooping loot, or the shortage
    /// after spending usable stock at the chosen station once when shopping.
    pub fn appraise(&self, item: &ShoppingItem, types: &FittingTypes, shopping: bool) -> Appraisal {
        let station = self.station.unwrap_or_default();
        let available = self
            .stock
            .get(&(station, item.type_id))
            .copied()
            .unwrap_or_default();
        let quantity = if shopping {
            (item.quantity - available).max(0)
        } else {
            item.quantity
        };
        let book = self.books.iter().find(|b| b.type_id == item.type_id);
        let orders = book.map_or(&[][..], |b| b.orders.as_slice());
        let volume = types
            .repackaged_volume(item.type_id)
            .filter(|v| v.is_finite() && *v > 0.0);
        let buy = station_fill(orders, station, item.type_id, quantity, false);
        let sell = station_fill(orders, station, item.type_id, quantity, true);
        let subtotal = |fill: VwapFill| (fill.filled > 0).then_some(fill.total_cost);
        let export = ExportRow {
            name: item.name.clone(),
            shortage_quantity: quantity,
            volume_m3: volume
                .map(|v| v * quantity as f64)
                .filter(|v| v.is_finite()),
            buy_subtotal_isk: subtotal(buy),
            sell_subtotal_isk: subtotal(sell),
            source_timestamp: book.map(|b| b.observed.clone()),
        };
        Appraisal {
            available,
            buy,
            sell,
            export,
            truncated: book.is_some_and(|b| b.truncated),
            density: sell
                .vwap
                .zip(volume)
                .map(|(price, v)| price / v)
                .filter(|v| v.is_finite()),
        }
    }
}

pub struct Appraisal {
    pub available: i64,
    pub buy: VwapFill,
    pub sell: VwapFill,
    pub truncated: bool,
    pub density: Option<f64>,
    pub export: ExportRow,
}

impl Appraisal {
    pub fn status(&self) -> &'static str {
        if self.export.shortage_quantity == 0 {
            "In stock"
        } else if self.buy.filled == 0 && self.sell.filled == 0 {
            "No quote"
        } else if self.truncated || !self.buy.complete || !self.sell.complete {
            "Partial quote"
        } else {
            "Complete quote"
        }
    }
}

fn format_for(path: &Path) -> Result<TableFormat, &'static str> {
    match path
        .extension()
        .and_then(|s| s.to_str())
        .map(str::to_ascii_lowercase)
        .as_deref()
    {
        Some("csv") => Ok(TableFormat::Csv),
        Some("tsv") => Ok(TableFormat::Tsv),
        _ => Err("Choose a .tsv or .csv file."),
    }
}

pub fn read_table(path: &Path) -> Result<(TableFormat, String), &'static str> {
    let format = format_for(path)?;
    let metadata = path.symlink_metadata().map_err(|_| "File unavailable.")?;
    if !metadata.is_file() || metadata.len() > MAX_INPUT_BYTES as u64 {
        return Err("Choose a regular file up to 512 KiB.");
    }
    let mut text = String::new();
    std::fs::File::open(path)
        .map_err(|_| "File unavailable.")?
        .take(MAX_INPUT_BYTES as u64 + 1)
        .read_to_string(&mut text)
        .map_err(|_| "Choose a readable UTF-8 file.")?;
    if text.len() > MAX_INPUT_BYTES {
        return Err("File exceeds 512 KiB.");
    }
    Ok((format, text))
}

/// Never overwrite an existing file or follow a destination symlink.
pub fn save_table(path: &Path, rows: &[ExportRow]) -> Result<(), &'static str> {
    let text = crate::daemon::shopping::export_table(rows, format_for(path)?);
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(path)
        .map_err(|_| "Use a new file in a writable folder.")?;
    file.write_all(text.as_bytes())
        .map_err(|_| "Write failed. File may be incomplete.")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app::state::{MarketSelection, PublicOrdersData};
    use crate::daemon::shopping::{recognized_header, RowStatus};
    use crate::pantry::indexer::PantryItem;

    #[test]
    fn shopping_interchange_multi_location_appraisal_and_shortage_round_trip() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("input.csv");
        std::fs::write(&input, "Item,Quantity,Location,Pilot\nTritanium,100,Station Alpha,Private Pilot\nTritanium,20,Station Beta,Private Pilot\nPyerite,50,Station Alpha,Private Pilot\nUnknown,3,Station Beta,Private Pilot\nTritanium,-1,Station Beta,Private Pilot").unwrap();
        let (format, draft) = read_table(&input).unwrap();
        let types = FittingTypes::shared_bundled().unwrap();
        let resolver = NameResolver::new();
        let mut shop = ShoppingState {
            mapping: recognized_header(&draft, format).unwrap(),
            format,
            draft,
            ..Default::default()
        };
        shop.preview_input(&resolver, &types);
        let item = |type_id, location_id, quantity, flag: &str| PantryItem {
            type_id,
            location_id,
            quantity,
            location_flag: flag.into(),
            ..Default::default()
        };
        shop.update_stock(Some(&PantrySnapshot::new(
            vec![
                item(34, 10, 40, "Hangar"),
                item(34, 10, 99, "Cargo"),
                item(34, 20, 500, "Hangar"),
                item(35, 10, 10, "Hangar"),
            ],
            vec![],
        )));
        let order = |price, volume_remain, is_buy_order| RegionalOrder {
            location_id: 10,
            type_id: 34,
            price,
            volume_remain,
            is_buy_order,
            ..Default::default()
        };
        shop.record_book(
            &MarketData {
                selection: MarketSelection {
                    type_id: 34,
                    type_name: "Tritanium".into(),
                    region_id: 1,
                    character_id: None,
                },
                public_orders: Ok(PublicOrdersData {
                    orders: vec![order(4.0, 30, true), order(5.0, 100, false)],
                    truncated: false,
                }),
                history: Ok(vec![]),
                character_orders: Ok(Default::default()),
            },
            chrono::DateTime::from_timestamp(1_800_000_000, 0).unwrap(),
        );
        let preview = shop.preview.as_ref().unwrap();
        assert_eq!(preview.rows.len(), 6);
        assert_eq!(preview.items.iter().map(|i| i.quantity).sum::<i64>(), 170);
        assert_eq!(preview.rows[4].status, RowStatus::Unresolved);
        assert!(matches!(preview.rows[5].status, RowStatus::Ignored(_)));
        let prices: Vec<_> = preview
            .items
            .iter()
            .map(|i| shop.appraise(i, &types, true))
            .collect();
        assert_eq!(prices[0].status(), "Partial quote");
        assert_eq!(prices[0].export.volume_m3, Some(0.8));
        assert_eq!(prices[0].density, Some(400.0));
        assert_eq!(prices[0].export.buy_subtotal_isk, Some(400.0));
        assert_eq!(prices[0].export.sell_subtotal_isk, Some(120.0));
        assert_eq!(prices[0].sell.wanted - prices[0].sell.filled, 50);
        assert_eq!(prices[1].status(), "No quote");
        assert_eq!(prices[1].export.buy_subtotal_isk, None);
        let rows: Vec<_> = prices.into_iter().map(|p| p.export).collect();
        for file in ["approved.csv", "approved.tsv"] {
            let path = dir.path().join(file);
            save_table(&path, &rows).unwrap();
            assert!(save_table(&path, &rows).is_err());
            let (format, output) = read_table(&path).unwrap();
            assert!(!output.contains("Station") && !output.contains("Private Pilot"));
            let mapping = recognized_header(&output, format).unwrap();
            let again = parse_shopping(&output, format, mapping, |name| {
                resolver.inventory_type(name, &types)
            })
            .unwrap();
            assert_eq!(
                again.items.iter().map(|i| i.quantity).collect::<Vec<_>>(),
                [80, 40]
            );
        }
        let summary = shop.loot_summary(&preview.items, &types);
        assert!(summary.contains("1.70 m³") && summary.contains("Subtotals"));
        assert!(!format!("{shop:?}").contains("Private Pilot"));
    }
}
