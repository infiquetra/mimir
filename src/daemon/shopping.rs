//! In-memory import previews and export for EVE shopping lists.
//!
//! The caller supplies the catalogue lookup and owns any clipboard or file
//! access. Only approved shortage fields can be passed to the exporters.

use std::collections::hash_map::Entry;
use std::collections::HashMap;
use std::fmt::{self, Write};

pub use crate::exploration::notebook::{
    MAX_PASTE_BYTES as MAX_INPUT_BYTES, MAX_PASTE_ROWS as MAX_INPUT_LINES,
};
const MAX_RECORD_BYTES: usize = 16 * 1024;
pub const MAX_COLUMNS: usize = 128;
// Spreadsheet numeric cells can lose precision above 15 decimal digits.
const MAX_SPREADSHEET_INTEGER: i64 = 999_999_999_999_999;

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum TableFormat {
    Csv,
    #[default]
    Tsv,
    Multibuy,
}

impl TableFormat {
    fn delimiter(self) -> Option<char> {
        match self {
            Self::Csv => Some(','),
            Self::Tsv => Some('\t'),
            Self::Multibuy => None,
        }
    }
}

#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub enum QuantityLocale {
    #[default]
    Plain,
    CommaGrouping,
    DotGrouping,
    SpaceGrouping,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ColumnMapping {
    /// Columns are zero-based. Multibuy uses only the quantity locale.
    pub name_column: usize,
    pub quantity_column: usize,
    pub has_header: bool,
    pub locale: QuantityLocale,
}

impl Default for ColumnMapping {
    fn default() -> Self {
        Self {
            name_column: 0,
            quantity_column: 1,
            has_header: false,
            locale: QuantityLocale::Plain,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ImportError {
    InputTooLarge,
    TooManyLines,
    InvalidMapping,
}

impl fmt::Display for ImportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::InputTooLarge => f.write_str("The list exceeds 512 KiB."),
            Self::TooManyLines => f.write_str("The list exceeds 5,000 lines."),
            Self::InvalidMapping => write!(
                f,
                "Choose different item and quantity columns within the first {MAX_COLUMNS} columns."
            ),
        }
    }
}

impl std::error::Error for ImportError {}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IgnoreReason {
    Blank,
    Header,
    RecognizedHeader,
    OversizedRecord,
    TooManyColumns,
    UnexpectedColumns,
    MalformedQuotes,
    MissingColumns,
    MissingName,
    InvalidQuantity,
    QuantityOverflow,
    InvalidMultibuyLine,
}

impl IgnoreReason {
    pub fn is_blank_or_recognized_header(self) -> bool {
        matches!(self, Self::Blank | Self::RecognizedHeader)
    }
}

impl fmt::Display for IgnoreReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let message = match self {
            Self::Blank => "Blank line",
            Self::Header | Self::RecognizedHeader => "Column headings",
            Self::OversizedRecord => "Row exceeds 16 KiB",
            Self::TooManyColumns => "Row exceeds 128 columns",
            Self::UnexpectedColumns => "CSV column count differs from the headings or mapping. Quote fields containing commas",
            Self::MalformedQuotes => "Malformed quoted field",
            Self::MissingColumns => "Mapped column is missing",
            Self::MissingName => "Item name is empty",
            Self::InvalidQuantity => {
                "Quantity must be a positive whole number in the selected format"
            }
            Self::QuantityOverflow => "Merged quantity exceeds the supported range",
            Self::InvalidMultibuyLine => "Expected an item followed by x and the quantity",
        };
        f.write_str(message)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RowStatus {
    Accepted,
    Merged,
    Ignored(IgnoreReason),
    Unresolved,
}

impl fmt::Display for RowStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Accepted => f.write_str("Accepted"),
            Self::Merged => f.write_str("Merged"),
            Self::Ignored(reason) => write!(f, "Ignored ({reason})"),
            Self::Unresolved => f.write_str("Unresolved"),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PreviewRow {
    /// One-based numbers. A quoted field can span several physical lines.
    pub line_number: usize,
    pub end_line_number: usize,
    pub original: String,
    pub name: Option<String>,
    pub corrected_name: Option<String>,
    pub quantity: Option<i64>,
    pub status: RowStatus,
    resolved: Option<(i64, String)>,
}

impl PreviewRow {
    fn new(line_number: usize, end_line_number: usize, original: &str) -> Self {
        Self {
            line_number,
            end_line_number,
            original: original.to_owned(),
            name: None,
            corrected_name: None,
            quantity: None,
            status: RowStatus::Ignored(IgnoreReason::Blank),
            resolved: None,
        }
    }

    fn read_item(
        &mut self,
        name: Option<&str>,
        quantity: Option<&str>,
        locale: QuantityLocale,
        resolve: &impl Fn(&str) -> Option<(i64, String)>,
    ) {
        self.name = name.map(str::to_owned);
        self.quantity = quantity.and_then(|text| parse_quantity(text, locale));
        self.status = match (name, quantity, self.quantity) {
            (None, _, _) | (_, None, _) => RowStatus::Ignored(IgnoreReason::MissingColumns),
            (_, _, None) => RowStatus::Ignored(IgnoreReason::InvalidQuantity),
            (Some(""), _, _) => RowStatus::Ignored(IgnoreReason::MissingName),
            (Some(name), _, Some(_)) => {
                self.resolved = resolve_name(name, resolve);
                RowStatus::Unresolved
            }
        };
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShoppingItem {
    pub type_id: i64,
    pub name: String,
    pub quantity: i64,
}

#[derive(Clone, Default, PartialEq, Eq)]
pub struct ShoppingPreview {
    pub rows: Vec<PreviewRow>,
    pub items: Vec<ShoppingItem>,
}

impl fmt::Debug for ShoppingPreview {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ShoppingPreview")
            .field("row_count", &self.rows.len())
            .field("item_count", &self.items.len())
            .finish()
    }
}

impl ShoppingPreview {
    /// Apply a correction to an item row with a valid quantity and recalculate
    /// its merged totals. An attempted name can still be unresolved.
    pub fn correct_name(
        &mut self,
        row_index: usize,
        name: &str,
        resolve: impl Fn(&str) -> Option<(i64, String)>,
    ) -> bool {
        let name = name.trim();
        let Some(row) = self.rows.get_mut(row_index) else {
            return false;
        };
        if row.name.is_none()
            || row.quantity.is_none()
            || name.is_empty()
            || name.len() > MAX_RECORD_BYTES
        {
            return false;
        }
        row.corrected_name = Some(name.to_owned());
        row.resolved = resolve_name(name, &resolve);
        row.status = RowStatus::Unresolved;
        tracing::debug!(
            resolved = row.resolved.is_some(),
            "[MARKET] shopping name corrected"
        );
        self.merge_items();
        true
    }

    fn merge_items(&mut self) {
        self.items.clear();
        let mut indices: HashMap<i64, usize> = HashMap::new();
        for row in &mut self.rows {
            let (Some((type_id, name)), Some(quantity)) = (&row.resolved, row.quantity) else {
                continue;
            };
            row.status = match indices.entry(*type_id) {
                Entry::Occupied(index) => {
                    let item = &mut self.items[*index.get()];
                    if let Some(total) = item.quantity.checked_add(quantity) {
                        item.quantity = total;
                        RowStatus::Merged
                    } else {
                        RowStatus::Ignored(IgnoreReason::QuantityOverflow)
                    }
                }
                Entry::Vacant(index) => {
                    index.insert(self.items.len());
                    self.items.push(ShoppingItem {
                        type_id: *type_id,
                        name: name.clone(),
                        quantity,
                    });
                    RowStatus::Accepted
                }
            };
        }
    }
}

fn resolve_name(
    name: &str,
    resolve: &impl Fn(&str) -> Option<(i64, String)>,
) -> Option<(i64, String)> {
    resolve(name).filter(|(type_id, name)| *type_id > 0 && !name.trim().is_empty())
}

fn check_input_limits(input: &str) -> Result<(), ImportError> {
    if input.len() > MAX_INPUT_BYTES {
        return Err(ImportError::InputTooLarge);
    }
    if input
        .split_terminator('\n')
        .take(MAX_INPUT_LINES + 1)
        .count()
        > MAX_INPUT_LINES
    {
        return Err(ImportError::TooManyLines);
    }
    Ok(())
}

/// Identify a unique pair of conventional name and quantity headings on the
/// first nonblank line. Explicit imports can also choose custom headings.
pub fn recognized_tsv_header(input: &str) -> Option<ColumnMapping> {
    recognized_header(input, TableFormat::Tsv)
}

pub fn recognized_header(input: &str, format: TableFormat) -> Option<ColumnMapping> {
    let delimiter = format.delimiter()?;
    check_input_limits(input).ok()?;
    let first = input
        .lines()
        .enumerate()
        .map(|(index, line)| without_bom(index, line))
        .find(|line| !line.trim().is_empty())?;
    if first.len() > MAX_RECORD_BYTES {
        return None;
    }
    let mut record = DelimitedRecord::new(delimiter);
    if !record.read_line(first).ok()? {
        return None;
    }
    known_header(&record.finish().ok()?)
}

/// Preview a bounded list. Oversized inputs and invalid mappings reject the
/// whole request. Within a valid input, each record keeps its original text
/// and its physical line range, including records omitted from totals.
/// Comma-separated rows must match the width of their header, or end at the
/// last mapped column when there is no header.
pub fn parse_shopping(
    input: &str,
    format: TableFormat,
    mapping: ColumnMapping,
    resolve: impl Fn(&str) -> Option<(i64, String)>,
) -> Result<ShoppingPreview, ImportError> {
    check_input_limits(input)?;
    let rows = if let Some(delimiter) = format.delimiter() {
        if mapping.name_column == mapping.quantity_column
            || mapping.name_column >= MAX_COLUMNS
            || mapping.quantity_column >= MAX_COLUMNS
        {
            return Err(ImportError::InvalidMapping);
        }
        parse_delimited(input, delimiter, mapping, &resolve)
    } else {
        parse_multibuy(input, mapping.locale, &resolve)
    };
    let mut preview = ShoppingPreview {
        rows,
        ..Default::default()
    };
    preview.merge_items();
    tracing::debug!(
        ?format,
        rows = preview.rows.len(),
        items = preview.items.len(),
        "[MARKET] shopping list previewed"
    );
    Ok(preview)
}

fn parse_quantity(text: &str, locale: QuantityLocale) -> Option<i64> {
    let text = text.trim();
    let separator = match locale {
        QuantityLocale::Plain => None,
        QuantityLocale::CommaGrouping => Some(','),
        QuantityLocale::DotGrouping => Some('.'),
        QuantityLocale::SpaceGrouping => text
            .chars()
            .find(|ch| matches!(ch, ' ' | '\u{a0}' | '\u{202f}')),
    };
    let mut value = 0_i64;
    if let Some(separator) = separator.filter(|&separator| text.contains(separator)) {
        let mut groups = text.split(separator);
        let first = groups.next()?;
        if first.is_empty() || first.len() > 3 || first.starts_with('0') {
            return None;
        }
        value = quantity_digits(value, first)?;
        for group in groups {
            if group.len() != 3 {
                return None;
            }
            value = quantity_digits(value, group)?;
        }
    } else {
        value = quantity_digits(value, text)?;
    }
    (value > 0).then_some(value)
}

fn spreadsheet_quantity(field: &str) -> &str {
    let trimmed = field.trim();
    trimmed
        .strip_prefix('\'')
        .filter(|digits| {
            quantity_digits(0, digits).is_some_and(|value| value > MAX_SPREADSHEET_INTEGER)
        })
        .unwrap_or(trimmed)
}

fn quantity_digits(value: i64, digits: &str) -> Option<i64> {
    digits.bytes().try_fold(value, |value, byte| {
        if !byte.is_ascii_digit() {
            return None;
        }
        value.checked_mul(10)?.checked_add(i64::from(byte - b'0'))
    })
}

fn without_bom(index: usize, line: &str) -> &str {
    if index == 0 {
        line.strip_prefix('\u{feff}').unwrap_or(line)
    } else {
        line
    }
}

fn split_line_ending(line: &str) -> (&str, &str) {
    if let Some(body) = line.strip_suffix("\r\n") {
        (body, "\r\n")
    } else if let Some(body) = line.strip_suffix('\n') {
        (body, "\n")
    } else {
        (line, "")
    }
}

fn parse_multibuy(
    input: &str,
    locale: QuantityLocale,
    resolve: &impl Fn(&str) -> Option<(i64, String)>,
) -> Vec<PreviewRow> {
    input
        .lines()
        .enumerate()
        .map(|(index, original)| {
            let mut row = PreviewRow::new(index + 1, index + 1, original);
            let line = without_bom(index, original).trim();
            if original.len() > MAX_RECORD_BYTES {
                row.status = RowStatus::Ignored(IgnoreReason::OversizedRecord);
            } else if !line.is_empty() {
                match line.rsplit_once(['x', 'X']) {
                    Some((name, quantity)) if name.ends_with(char::is_whitespace) => {
                        row.read_item(Some(name.trim()), Some(quantity), locale, resolve);
                    }
                    _ => row.status = RowStatus::Ignored(IgnoreReason::InvalidMultibuyLine),
                }
            }
            row
        })
        .collect()
}

fn known_header(fields: &[String]) -> Option<ColumnMapping> {
    let unique_column = |names: &[&str]| {
        let mut matches = fields.iter().enumerate().filter(|(_, field)| {
            names
                .iter()
                .any(|name| field.trim().eq_ignore_ascii_case(name))
        });
        let (position, _) = matches.next()?;
        matches.next().is_none().then_some(position)
    };
    let name_column = unique_column(&["name", "item", "item name", "type", "type name"])?;
    let quantity_column = unique_column(&["quantity", "qty", "shortage quantity (units)"])?;
    Some(ColumnMapping {
        name_column,
        quantity_column,
        has_header: true,
        ..Default::default()
    })
}

fn parse_delimited(
    input: &str,
    delimiter: char,
    mapping: ColumnMapping,
    resolve: &impl Fn(&str) -> Option<(i64, String)>,
) -> Vec<PreviewRow> {
    let mut rows = Vec::new();
    let mut lines = input.split_inclusive('\n').enumerate();
    let mut offset = 0;
    let mut header_pending = mapping.has_header;
    let mut csv_width =
        (delimiter == ',').then_some(1 + mapping.name_column.max(mapping.quantity_column));
    while let Some((index, line)) = lines.next() {
        let start = offset;
        offset += line.len();
        let (body, mut ending) = split_line_ending(line);
        let mut current = without_bom(index, body);
        if body.len() <= MAX_RECORD_BYTES && current.trim().is_empty() {
            rows.push(PreviewRow::new(index + 1, index + 1, body));
            continue;
        }

        let mut end_index = index;
        let mut record = DelimitedRecord::new(delimiter);
        let fields = loop {
            if offset - start - ending.len() > MAX_RECORD_BYTES {
                break Err(IgnoreReason::OversizedRecord);
            }
            match record.read_line(current) {
                Ok(true) => break record.finish(),
                Err(reason) => break Err(reason),
                Ok(false) => {
                    let Some((next_index, next_line)) = lines.next() else {
                        break Err(IgnoreReason::MalformedQuotes);
                    };
                    record.field.push_str(ending);
                    (current, ending) = split_line_ending(next_line);
                    offset += next_line.len();
                    end_index = next_index;
                }
            }
        };

        let mut row = PreviewRow::new(
            index + 1,
            end_index + 1,
            &input[start..offset - ending.len()],
        );
        match fields {
            Ok(fields) if header_pending => {
                if csv_width.is_some() {
                    csv_width = Some(fields.len());
                }
                let known_mapping = known_header(&fields).is_some_and(|known| {
                    known.name_column == mapping.name_column
                        && known.quantity_column == mapping.quantity_column
                });
                row.status = RowStatus::Ignored(if known_mapping {
                    IgnoreReason::RecognizedHeader
                } else {
                    IgnoreReason::Header
                });
            }
            Ok(fields) if csv_width.is_some_and(|width| width != fields.len()) => {
                row.status = RowStatus::Ignored(IgnoreReason::UnexpectedColumns);
            }
            Ok(fields) => row.read_item(
                fields
                    .get(mapping.name_column)
                    .map(|field| spreadsheet_name(field)),
                fields
                    .get(mapping.quantity_column)
                    .map(|field| spreadsheet_quantity(field)),
                mapping.locale,
                resolve,
            ),
            Err(reason) => row.status = RowStatus::Ignored(reason),
        }
        header_pending = false;
        rows.push(row);
    }
    rows
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FieldState {
    Start,
    Unquoted,
    Quoted,
    QuoteClosed,
}

struct DelimitedRecord {
    delimiter: char,
    state: FieldState,
    fields: Vec<String>,
    field: String,
}

impl DelimitedRecord {
    fn new(delimiter: char) -> Self {
        Self {
            delimiter,
            state: FieldState::Start,
            fields: Vec::new(),
            field: String::new(),
        }
    }

    fn read_line(&mut self, line: &str) -> Result<bool, IgnoreReason> {
        for ch in line.chars() {
            match (self.state, ch) {
                (FieldState::Start | FieldState::QuoteClosed, '"') => {
                    if self.state == FieldState::QuoteClosed {
                        self.field.push('"');
                    }
                    self.state = FieldState::Quoted;
                }
                (FieldState::Quoted, '"') => self.state = FieldState::QuoteClosed,
                (FieldState::Quoted, ch) => self.field.push(ch),
                (_, ch) if ch == self.delimiter => {
                    self.finish_field()?;
                    self.state = FieldState::Start;
                }
                (FieldState::Unquoted, '"') | (FieldState::QuoteClosed, _) => {
                    return Err(IgnoreReason::MalformedQuotes);
                }
                (_, ch) => {
                    self.field.push(ch);
                    self.state = FieldState::Unquoted;
                }
            }
        }
        Ok(self.state != FieldState::Quoted)
    }

    fn finish_field(&mut self) -> Result<(), IgnoreReason> {
        if self.fields.len() >= MAX_COLUMNS {
            return Err(IgnoreReason::TooManyColumns);
        }
        self.fields.push(std::mem::take(&mut self.field));
        Ok(())
    }

    fn finish(mut self) -> Result<Vec<String>, IgnoreReason> {
        self.finish_field()?;
        Ok(self.fields)
    }
}

fn formula_prefix(text: &str) -> bool {
    let text = text
        .trim_start_matches(|ch: char| ch.is_whitespace() || ch.is_control() || ch == '\u{feff}');
    text.starts_with(['=', '+', '-', '@', '＝', '＋', '－', '＠'])
}

fn spreadsheet_name(field: &str) -> &str {
    field
        .strip_prefix('\'')
        .filter(|rest| rest.starts_with('\'') || formula_prefix(rest))
        .unwrap_or_else(|| field.trim())
}

#[derive(Debug, Clone, PartialEq)]
pub struct ExportRow {
    pub name: String,
    pub shortage_quantity: i64,
    pub volume_m3: Option<f64>,
    pub buy_subtotal_isk: Option<f64>,
    pub sell_subtotal_isk: Option<f64>,
    pub source_timestamp: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultibuyExport {
    pub text: String,
    pub excluded_rows: usize,
}

/// Export positive shortages with quantities, measurement units and the
/// source time. Unavailable numeric values are left empty.
pub fn export_table(rows: &[ExportRow], format: TableFormat) -> String {
    let Some(delimiter) = format.delimiter() else {
        return export_multibuy(rows).text;
    };
    let headings = [
        "Name",
        "Shortage quantity (units)",
        "Volume (m³)",
        "Buy subtotal (ISK)",
        "Sell subtotal (ISK)",
        "Source timestamp (UTC)",
    ];
    let mut text = String::new();
    for (index, heading) in headings.iter().enumerate() {
        if index != 0 {
            text.push(delimiter);
        }
        text.push_str(heading);
    }
    for row in rows
        .iter()
        .filter(|row| row.shortage_quantity > 0 && !row.name.trim().is_empty())
    {
        text.push('\n');
        write_spreadsheet_text(&mut text, &row.name);
        text.push(delimiter);
        if row.shortage_quantity > MAX_SPREADSHEET_INTEGER {
            let _ = write!(text, "\"'{}\"", row.shortage_quantity);
        } else {
            let _ = write!(text, "{}", row.shortage_quantity);
        }
        for value in [row.volume_m3, row.buy_subtotal_isk, row.sell_subtotal_isk] {
            text.push(delimiter);
            if let Some(value) = value.filter(|&value| value.is_finite() && value >= 0.0) {
                let normalized = if value == 0.0 { 0.0 } else { value };
                let _ = write!(text, "{normalized}");
            }
        }
        text.push(delimiter);
        if let Some(timestamp) = &row.source_timestamp {
            write_spreadsheet_text(&mut text, timestamp);
        }
    }
    text
}

fn write_spreadsheet_text(text: &mut String, value: &str) {
    text.push('"');
    // Escape a literal leading apostrophe too, so a round trip can tell it
    // apart from the apostrophe added to disable formula interpretation.
    if formula_prefix(value) || value.starts_with('\'') {
        text.push('\'');
    }
    for ch in value.chars() {
        if ch == '"' {
            text.push('"');
        }
        text.push(ch);
    }
    text.push('"');
}

pub(crate) fn safe_multibuy_name(name: &str) -> bool {
    !name.trim().is_empty()
        && !formula_prefix(name)
        && !name
            .chars()
            .any(|ch| ch.is_control() || matches!(ch, '\u{2028}' | '\u{2029}'))
}

/// Produce one EVE-compatible `Name xQuantity` line per positive shortage.
/// An unsafe name cannot be represented by changing its spelling, so report
/// that omission for the caller to surface alongside the export.
pub fn export_multibuy(rows: &[ExportRow]) -> MultibuyExport {
    let mut export = MultibuyExport::default();
    for row in rows.iter().filter(|row| row.shortage_quantity > 0) {
        let name = row.name.trim();
        if !safe_multibuy_name(&row.name) {
            export.excluded_rows += 1;
            continue;
        }
        if !export.text.is_empty() {
            export.text.push('\n');
        }
        let _ = write!(export.text, "{name} x{}", row.shortage_quantity);
    }
    export
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;
    use std::fs;

    use super::*;

    fn resolve(name: &str) -> Option<(i64, String)> {
        let (id, canonical) = match name {
            "Tritanium" | "tritanium" => (34, "Tritanium"),
            "Rifter" => (587, "Rifter"),
            "Plate, \"Test\"" => (101, "Plate, \"Test\""),
            "=SUM(1,2)" => (102, "=SUM(1,2)"),
            " \t\r+name" => (103, " \t\r+name"),
            "-name" => (104, "-name"),
            "@name" => (105, "@name"),
            "'=literal" => (106, "'=literal"),
            _ => return None,
        };
        Some((id, canonical.to_owned()))
    }

    fn export_row(name: &str, shortage_quantity: i64) -> ExportRow {
        ExportRow {
            name: name.to_owned(),
            shortage_quantity,
            volume_m3: None,
            buy_subtotal_isk: None,
            sell_subtotal_isk: None,
            source_timestamp: None,
        }
    }

    #[test]
    fn shopping_interchange_csv_accounts_for_original_lines_and_corrections() {
        let source = concat!(
            "\u{feff}Count,Personal location,Catalogue designation\r\n",
            "\"1,234\",\"A, lower bay\",\"Plate, \"\"Test\"\"\"\r\n",
            "2,\"B\r\nsecond floor\",Tritanium\r\n",
            "3,C,tritanium\r\n",
            "8,Somewhere,Typo\r\n",
            "\r\n",
            "9,Elsewhere,\"Rifter\"trailing text\r\n"
        );
        let mapping = ColumnMapping {
            name_column: 2,
            quantity_column: 0,
            has_header: true,
            locale: QuantityLocale::CommaGrouping,
        };
        let mut preview = parse_shopping(source, TableFormat::Csv, mapping, resolve).unwrap();
        let statuses: Vec<_> = preview.rows.iter().map(|row| row.status).collect();
        assert_eq!(
            statuses,
            [
                RowStatus::Ignored(IgnoreReason::Header),
                RowStatus::Accepted,
                RowStatus::Accepted,
                RowStatus::Merged,
                RowStatus::Unresolved,
                RowStatus::Ignored(IgnoreReason::Blank),
                RowStatus::Ignored(IgnoreReason::MalformedQuotes),
            ]
        );
        assert_eq!(
            (preview.rows[2].line_number, preview.rows[2].end_line_number),
            (3, 4)
        );
        assert_eq!(
            preview.rows[2].original,
            "2,\"B\r\nsecond floor\",Tritanium"
        );
        assert_eq!(
            preview.rows[0].original,
            "\u{feff}Count,Personal location,Catalogue designation"
        );
        assert_eq!(preview.items[0].quantity, 1_234);
        assert_eq!(preview.items[1].quantity, 5);
        assert!(preview.correct_name(4, "Tritanium", resolve));
        assert_eq!(preview.rows[4].original, "8,Somewhere,Typo");
        assert_eq!(preview.rows[4].name.as_deref(), Some("Typo"));
        assert_eq!(preview.rows[4].corrected_name.as_deref(), Some("Tritanium"));
        assert_eq!(preview.rows[4].status, RowStatus::Merged);
        assert_eq!(preview.items[1].quantity, 13);
        assert!(!preview.correct_name(5, "Rifter", resolve));
    }

    #[test]
    fn shopping_interchange_selects_integer_grouping_and_checks_merge_overflow() {
        for (locale, valid, invalid) in [
            (QuantityLocale::Plain, "1234", "1,234"),
            (QuantityLocale::CommaGrouping, "1,234", "1.234"),
            (QuantityLocale::DotGrouping, "1.234", "1,234"),
            (QuantityLocale::SpaceGrouping, "1\u{202f}234", "1.234"),
        ] {
            let input = format!(
                "Rifter\t{valid}\nRifter\t{invalid}\nRifter\t1,25\nRifter\t1.25\nRifter\t1e3\nRifter\t+1\nRifter\t-1\nRifter\t0\nRifter\t9223372036854775808"
            );
            let mapping = ColumnMapping {
                locale,
                ..Default::default()
            };
            let preview = parse_shopping(&input, TableFormat::Tsv, mapping, resolve).unwrap();
            assert_eq!(preview.items[0].quantity, 1_234);
            assert!(preview.rows[1..]
                .iter()
                .all(|row| row.status == RowStatus::Ignored(IgnoreReason::InvalidQuantity)));
        }
        let mut preview = parse_shopping(
            "Rifter x9223372036854775807\nRifter x1\nnot an order\nTritanium x2",
            TableFormat::Multibuy,
            ColumnMapping::default(),
            resolve,
        )
        .unwrap();
        assert_eq!(
            preview.rows[1].status,
            RowStatus::Ignored(IgnoreReason::QuantityOverflow)
        );
        assert_eq!(
            preview.rows[2].status,
            RowStatus::Ignored(IgnoreReason::InvalidMultibuyLine)
        );
        assert!(preview.correct_name(1, "Tritanium", resolve));
        assert_eq!(preview.rows[1].status, RowStatus::Accepted);
        assert_eq!(preview.rows[3].status, RowStatus::Merged);
        assert_eq!(preview.items[1].quantity, 3);
    }

    #[test]
    fn shopping_interchange_bounds_input_before_resolving_and_previews_bad_records() {
        let calls = Cell::new(0);
        let count_resolve = |name: &str| {
            calls.set(calls.get() + 1);
            resolve(name)
        };
        for (input, error) in [
            ("x".repeat(MAX_INPUT_BYTES + 1), ImportError::InputTooLarge),
            (
                "Rifter\t1\n".repeat(MAX_INPUT_LINES + 1),
                ImportError::TooManyLines,
            ),
        ] {
            assert_eq!(
                parse_shopping(
                    &input,
                    TableFormat::Tsv,
                    ColumnMapping::default(),
                    count_resolve
                ),
                Err(error)
            );
        }
        assert_eq!(calls.get(), 0);
        let oversized = "x".repeat(MAX_RECORD_BYTES + 1);
        let extra_columns = "\t1".repeat(MAX_COLUMNS);
        let mapping = ColumnMapping {
            name_column: 0,
            quantity_column: 0,
            ..Default::default()
        };
        assert_eq!(
            parse_shopping("Rifter\t1", TableFormat::Tsv, mapping, count_resolve),
            Err(ImportError::InvalidMapping)
        );
        let source = format!("{oversized}\nRifter{extra_columns}\nRifter\t3");
        let preview = parse_shopping(
            &source,
            TableFormat::Tsv,
            ColumnMapping::default(),
            count_resolve,
        )
        .unwrap();
        assert_eq!(
            preview.rows[0].status,
            RowStatus::Ignored(IgnoreReason::OversizedRecord)
        );
        assert_eq!(preview.rows[0].original, oversized);
        assert_eq!(
            preview.rows[1].status,
            RowStatus::Ignored(IgnoreReason::TooManyColumns)
        );
        assert_eq!(preview.rows[2].status, RowStatus::Accepted);
        assert_eq!(calls.get(), 1);
    }

    #[test]
    fn shopping_interchange_recognizes_only_unambiguous_known_tsv_headings() {
        let source = "\nLOCATION\tQUANTITY\tITEM NAME\nBay\t2\tRifter";
        let mapping = recognized_tsv_header(source).unwrap();
        assert_eq!((mapping.name_column, mapping.quantity_column), (2, 1));
        let preview = parse_shopping(source, TableFormat::Tsv, mapping, resolve).unwrap();
        assert_eq!(
            preview.rows[0].status,
            RowStatus::Ignored(IgnoreReason::Blank)
        );
        assert_eq!(
            preview.rows[1].status,
            RowStatus::Ignored(IgnoreReason::RecognizedHeader)
        );
        assert_eq!(preview.items[0].quantity, 2);
        for header in [
            "Real name\tQuantity",
            "Name\tQuantity\tQty",
            "Name and Quantity",
        ] {
            assert_eq!(recognized_tsv_header(header), None);
        }
        assert_eq!(
            recognized_header("\"QUANTITY\",\"NAME\"", TableFormat::Csv),
            Some(ColumnMapping {
                name_column: 1,
                quantity_column: 0,
                has_header: true,
                ..Default::default()
            })
        );
    }

    #[test]
    fn shopping_interchange_local_file_round_trip_omits_location_and_unapproved_quantities() {
        let dir = tempfile::tempdir().unwrap();
        let input = dir.path().join("inventory.tsv");
        fs::write(
            &input,
            "Location\tPilot\tName\tQuantity\nPrivate Bay A\tPilot One\tTritanium\t7\nPrivate Bay B\tPilot Two\tTritanium\t4\nPrivate Bay B\tPilot One\tRifter\t3\nPrivate Bay C\tPilot Two\tUnknown ship\t5\n",
        )
        .unwrap();
        let source = fs::read_to_string(&input).unwrap();
        let mapping = recognized_tsv_header(&source).unwrap();
        let preview = parse_shopping(&source, TableFormat::Tsv, mapping, resolve).unwrap();
        let accepted: i64 = preview.items.iter().map(|item| item.quantity).sum();
        let excluded: i64 = preview
            .rows
            .iter()
            .filter(|row| row.status == RowStatus::Unresolved)
            .filter_map(|row| row.quantity)
            .sum();
        assert_eq!((accepted, excluded, accepted + excluded), (14, 5, 19));
        let mut quote = export_row(&preview.items[0].name, preview.items[0].quantity - 2);
        quote.volume_m3 = Some(0.09);
        quote.sell_subtotal_isk = Some(37.6);
        quote.source_timestamp = Some("2026-12-12T14:00:00Z".to_owned());
        let order = [quote, export_row(&preview.items[1].name, 0)];
        for (format, extension) in [(TableFormat::Csv, "csv"), (TableFormat::Tsv, "tsv")] {
            let export = dir.path().join(format!("shortage.{extension}"));
            fs::write(&export, export_table(&order, format)).unwrap();
            let text = fs::read_to_string(&export).unwrap();
            for omitted in [
                "Private Bay",
                "Pilot One",
                "Pilot Two",
                "Unknown ship",
                "Rifter",
            ] {
                assert!(!text.contains(omitted));
            }
            assert!(text.contains("Volume (m³)"));
            assert!(text.contains("Buy subtotal (ISK)"));
            assert!(text.contains("2026-12-12T14:00:00Z"));
            let separator = if format == TableFormat::Csv {
                ','
            } else {
                '\t'
            };
            assert!(text.contains(&format!("0.09{separator}{separator}37.6")));
            let mapping = ColumnMapping {
                has_header: true,
                ..Default::default()
            };
            let round_trip = parse_shopping(&text, format, mapping, resolve).unwrap();
            assert_eq!(round_trip.items.len(), 1);
            assert_eq!(round_trip.items[0].quantity, 9);
        }
    }

    #[test]
    fn shopping_interchange_neutralizes_formula_cells_and_multibuy_is_safe() {
        let order = [
            export_row("=SUM(1,2)", 1),
            export_row(" \t\r+name", 2),
            export_row("-name", 3),
            export_row("@name", 4),
            export_row("'=literal", 5),
            export_row("Tritanium", 6),
            export_row("Rifter\nTritanium", 8),
        ];
        for format in [TableFormat::Csv, TableFormat::Tsv] {
            let text = export_table(&order[..6], format);
            for escaped in [
                "\"'=SUM(1,2)\"",
                "\"' \t\r+name\"",
                "\"'-name\"",
                "\"'@name\"",
                "\"''=literal\"",
            ] {
                assert!(text.contains(escaped), "missing escaped cell: {escaped:?}");
            }
            let mapping = ColumnMapping {
                has_header: true,
                ..Default::default()
            };
            let imported = parse_shopping(&text, format, mapping, resolve).unwrap();
            assert_eq!(imported.items.len(), 6);
            assert_eq!(
                imported.items.iter().map(|item| item.quantity).sum::<i64>(),
                21
            );
        }
        let multibuy = export_multibuy(&order);
        assert_eq!(multibuy.text, "'=literal x5\nTritanium x6");
        assert_eq!(multibuy.excluded_rows, 5);
        let imported = parse_shopping(
            &multibuy.text,
            TableFormat::Multibuy,
            ColumnMapping::default(),
            resolve,
        )
        .unwrap();
        assert_eq!(
            imported.items.iter().map(|item| item.quantity).sum::<i64>(),
            11
        );
    }

    #[test]
    fn shopping_interchange_large_quantities_export_as_exact_spreadsheet_text() {
        for format in [TableFormat::Csv, TableFormat::Tsv] {
            let text = export_table(&[export_row("Tritanium", i64::MAX)], format);
            assert!(text.contains("\"'9223372036854775807\""));
            let mapping = recognized_header(&text, format).unwrap();
            let preview = parse_shopping(&text, format, mapping, resolve).unwrap();
            assert_eq!(preview.items[0].quantity, i64::MAX);
        }
    }

    #[test]
    fn shopping_interchange_csv_does_not_accept_the_first_part_of_a_split_quantity() {
        let mapping = ColumnMapping {
            locale: QuantityLocale::CommaGrouping,
            ..Default::default()
        };
        let preview = parse_shopping(
            "Rifter,1,234\nRifter,\"1,234\"",
            TableFormat::Csv,
            mapping,
            resolve,
        )
        .unwrap();
        assert!(matches!(preview.rows[0].status, RowStatus::Ignored(_)));
        assert_eq!(preview.items[0].quantity, 1_234);

        let mapping = ColumnMapping {
            has_header: true,
            ..mapping
        };
        let preview = parse_shopping(
            "Name,Quantity,Location\nRifter,1,234,Somewhere\nRifter,\"1,234\",Somewhere",
            TableFormat::Csv,
            mapping,
            resolve,
        )
        .unwrap();
        assert!(matches!(preview.rows[1].status, RowStatus::Ignored(_)));
        assert_eq!(preview.items[0].quantity, 1_234);
    }
}
