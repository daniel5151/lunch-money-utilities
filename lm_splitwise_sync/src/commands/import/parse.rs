//! Offline parsing and validation of Splitwise group CSV exports.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use rust_decimal::Decimal;

use crate::api::Currency;

const FIXED_HEADERS: [&str; 5] = ["Date", "Description", "Category", "Cost", "Currency"];
const EXPECTED_NAME: &str = "<group-slug>_<YYYY-MM-DD>_export.csv";

pub(super) struct Row {
    pub date: jiff::civil::Date,
    /// Whitespace-normalized.
    pub description: String,
    pub category: String,
    pub cost: Decimal,
    pub currency: Currency,
    pub payment: bool,
    /// The user's net balance (positive means they are owed).
    pub net: Decimal,
}

pub(super) struct ExportFile {
    pub path: PathBuf,
    pub slug: String,
    pub export_date: jiff::civil::Date,
    /// All expense rows, including those not involving the user.
    pub rows: Vec<Row>,
    /// The user's footer balance per currency.
    pub balances: Vec<(Currency, Decimal)>,
}

pub(super) fn normalize_whitespace(s: &str) -> String {
    s.split_whitespace().collect::<Vec<_>>().join(" ")
}

/// Strip the `<secs>_<nanos>_<seq>_` prefix which `lm-web` adds to uploads.
fn strip_upload_prefix(name: &str) -> &str {
    let mut rest = name;
    for _ in 0..3 {
        match rest.split_once('_') {
            Some((num, tail)) if !num.is_empty() && num.bytes().all(|b| b.is_ascii_digit()) => {
                rest = tail;
            }
            _ => return name,
        }
    }
    rest
}

/// Strip a browser's duplicate-download suffix, such as ` (1)`.
fn strip_copy_suffix(stem: &str) -> &str {
    stem.strip_suffix(')')
        .and_then(|s| s.rsplit_once(" ("))
        .filter(|(_, n)| !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()))
        .map_or(stem, |(base, _)| base)
}

fn parse_file_name(path: &Path) -> Option<(String, jiff::civil::Date)> {
    let name = path.file_name()?.to_str()?;
    let (stem, extension) = name.rsplit_once('.')?;
    if !extension.eq_ignore_ascii_case("csv") {
        return None;
    }
    let (rest, date) = strip_copy_suffix(stem)
        .strip_suffix("_export")?
        .rsplit_once('_')?;
    if date.len() != "YYYY-MM-DD".len() {
        return None;
    }
    let slug = strip_upload_prefix(rest);
    if slug.is_empty() {
        return None;
    }
    Some((slug.to_string(), date.parse().ok()?))
}

/// The 1-based line number of the record at byte offset `start`. The offset may
/// precede blank lines which the CSV reader skips over.
fn line_number(content: &str, start: usize) -> usize {
    let bytes = content.as_bytes();
    let skipped = bytes[start..]
        .iter()
        .take_while(|&&b| b == b'\r' || b == b'\n')
        .count();
    bytes[..start + skipped]
        .iter()
        .filter(|&&b| b == b'\n')
        .count()
        + 1
}

pub(super) fn parse_export_file(path: &Path, csv_name: Option<&str>) -> anyhow::Result<ExportFile> {
    let (slug, export_date) = parse_file_name(path).with_context(|| {
        format!(
            "Unexpected file name '{}': expected a Splitwise group export named like {}",
            path.display(),
            EXPECTED_NAME
        )
    })?;

    let content = std::fs::read_to_string(path)
        .with_context(|| format!("Failed to read '{}'", path.display()))?;
    let content = content.strip_prefix('\u{feff}').unwrap_or(&content);

    let mut reader = csv::ReaderBuilder::new()
        .flexible(true)
        .trim(csv::Trim::All)
        .from_reader(content.as_bytes());

    let headers = reader
        .headers()
        .with_context(|| format!("Failed to read the CSV header of '{}'", path.display()))?
        .clone();
    if headers.len() < FIXED_HEADERS.len()
        || !headers.iter().zip(FIXED_HEADERS).all(|(a, b)| a == b)
    {
        anyhow::bail!(
            "'{}' is not a Splitwise group export: the header must start with {}",
            path.display(),
            FIXED_HEADERS.join(",")
        );
    }

    let members: Vec<&str> = headers.iter().skip(FIXED_HEADERS.len()).collect();
    let matches: Vec<usize> = members
        .iter()
        .enumerate()
        .filter(|(_, member)| Some(**member) == csv_name)
        .map(|(idx, _)| idx + FIXED_HEADERS.len())
        .collect();
    let &[my_column] = matches.as_slice() else {
        let problem = match csv_name {
            None => "`csv_name` is not configured".to_string(),
            Some(name) if matches.is_empty() => format!("No member column matches '{}'", name),
            Some(name) => format!("More than one member column matches '{}'", name),
        };
        anyhow::bail!(
            "{} for '{}'. Member columns in this file: {}.\n\
            Set `csv_name` under `[splitwise]` in lm_utils.toml to your name exactly as it appears there.",
            problem,
            path.display(),
            members
                .iter()
                .map(|m| format!("\"{}\"", m))
                .collect::<Vec<_>>()
                .join(", ")
        );
    };

    let mut rows: Vec<Row> = Vec::new();
    let mut balances: Vec<(Currency, Decimal)> = Vec::new();

    for record in reader.records() {
        let record =
            record.with_context(|| format!("Failed to parse CSV file '{}'", path.display()))?;
        let start = record.position().map_or(0, |p| p.byte() as usize);
        let at = format!("'{}' line {}", path.display(), line_number(content, start));

        if record.len() != headers.len() {
            anyhow::bail!(
                "{}: expected {} fields, found {}",
                at,
                headers.len(),
                record.len()
            );
        }

        let parse_amount = |idx: usize| {
            record[idx]
                .parse::<Decimal>()
                .with_context(|| format!("{}: invalid amount '{}'", at, &record[idx]))
        };

        let currency = &record[4];
        if currency.len() != 3 || !currency.bytes().all(|b| b.is_ascii_alphabetic()) {
            anyhow::bail!("{}: invalid currency '{}'", at, currency);
        }
        let currency = Currency::new(currency);

        if &record[1] == "Total balance" && record[2].is_empty() && record[3].is_empty() {
            if balances.iter().any(|(c, _)| *c == currency) {
                anyhow::bail!("{}: second total balance row for {}", at, currency);
            }
            balances.push((currency, parse_amount(my_column)?));
            continue;
        }

        if !balances.is_empty() {
            anyhow::bail!("{}: expense row after the total balance", at);
        }

        let date = record[0]
            .parse::<jiff::civil::Date>()
            .with_context(|| format!("{}: invalid date '{}'", at, &record[0]))?;
        let cost = parse_amount(3)?;
        let mut net = Decimal::ZERO;
        for idx in FIXED_HEADERS.len()..headers.len() {
            let amount = parse_amount(idx)?;
            if idx == my_column {
                net = amount;
            }
        }

        rows.push(Row {
            date,
            description: normalize_whitespace(&record[1]),
            category: record[2].to_string(),
            cost,
            currency,
            payment: &record[2] == "Payment",
            net,
        });
    }

    // The footer is what shows that the export is complete.
    if balances.is_empty() {
        anyhow::bail!(
            "'{}' has no total balance row; the export looks incomplete",
            path.display()
        );
    }
    if let Some(row) = rows
        .iter()
        .find(|r| !balances.iter().any(|(c, _)| *c == r.currency))
    {
        anyhow::bail!(
            "'{}' has no total balance row for {}; the export looks incomplete",
            path.display(),
            row.currency
        );
    }
    for (currency, balance) in &balances {
        let sum: Decimal = rows
            .iter()
            .filter(|r| r.currency == *currency)
            .map(|r| r.net)
            .sum();
        if sum != *balance {
            anyhow::bail!(
                "'{}': your {} rows add up to {}, but the total balance says {}; the export looks incomplete or edited",
                path.display(),
                currency,
                sum,
                balance
            );
        }
    }

    Ok(ExportFile {
        path: path.to_path_buf(),
        slug,
        export_date,
        rows,
        balances,
    })
}
