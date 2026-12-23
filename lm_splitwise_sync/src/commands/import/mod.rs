//! Offline import of Splitwise group CSV exports into Lunch Money.
//!
//! This must not talk to Splitwise. CSV exports have no expense IDs, so rows are
//! matched against the `custom_metadata` of existing transactions (never against
//! payee, notes, date, or amount, which the user is free to edit).

mod parse;

use std::collections::HashMap;
use std::collections::HashSet;

use anstream::println;
use parse::ExportFile;
use parse::Row;
use rust_decimal::Decimal;

use crate::api::Currency;
use crate::api::ExternalId;
use crate::api::lunch_money::schema::CategoryId;
use crate::api::lunch_money::schema::InsertObject;
use crate::api::lunch_money::schema::ManualAccount;
use crate::api::lunch_money::schema::ManualAccountId;
use crate::api::lunch_money::schema::Transaction;
use crate::api::lunch_money::schema::TransactionId;
use crate::api::lunch_money::schema::TransactionStatus;
use crate::api::lunch_money::schema::UpdateObject;
use crate::commands::sync::FetchLunchMoneyTransactionsArgs;
use crate::commands::sync::PlannedTags;
use crate::commands::sync::PrintAndLogSyncPlanArgs;
use crate::commands::sync::ResolvedCategories;
use crate::commands::sync::SyncPlan;
use crate::commands::sync::fetch_lunch_money_transactions;
use crate::commands::sync::is_loan_account;
use crate::commands::sync::plan_tags;
use crate::commands::sync::print_and_log_sync_plan;
use crate::commands::sync::resolve_categories;
use crate::commands::sync::resolve_force_category;
use crate::commands::sync::verify_target_accounts;
use crate::metadata::LunchMoneyTxMetadata;
use crate::metadata::LunchMoneyTxMetadataExpense;
use crate::style::*;

/// Days either side of a payment in which to look for the matching bank transaction.
const SETTLE_UP_WINDOW_DAYS: i64 = 7;

#[derive(Clone, Copy)]
enum Outcome {
    New,
    /// Already imported from a CSV export.
    Csv,
    /// Imported from a CSV export, but the user's share has since changed.
    CsvChanged(usize),
    /// Already imported through the Splitwise API.
    Api(usize),
    /// Imported through the Splitwise API with a different share.
    ApiChanged(usize),
}

/// A CSV row involving the user.
struct Item<'a> {
    file: usize,
    row: &'a Row,
    outcome: Outcome,
}

/// Give each unmatched item the first unconsumed transaction accepted by `accepts`.
fn match_pass(
    items: &mut [Item<'_>],
    txs: &[Transaction],
    consumed: &mut HashSet<TransactionId>,
    accepts: impl Fn(&Item<'_>, &LunchMoneyTxMetadata) -> bool,
    outcome: impl Fn(usize) -> Outcome,
) {
    for item in items {
        if !matches!(item.outcome, Outcome::New) {
            continue;
        }
        let found = txs.iter().position(|t| {
            !consumed.contains(&t.id) && metadata(t).is_some_and(|meta| accepts(item, meta))
        });
        if let Some(idx) = found {
            consumed.insert(txs[idx].id);
            item.outcome = outcome(idx);
        }
    }
}

fn metadata(t: &Transaction) -> Option<&LunchMoneyTxMetadata> {
    t.custom_metadata.as_ref().and_then(|m| m.as_expected())
}

/// Whether `meta` is a CSV import of `row`, ignoring the user's share.
fn is_same_csv_row(meta: &LunchMoneyTxMetadata, slug: &str, row: &Row) -> bool {
    matches!(
        meta,
        LunchMoneyTxMetadata::Csv {
            group,
            date,
            description,
            payment,
            cost,
            currency,
            ..
        } if group == slug
            && *payment == row.payment
            && *date == row.date
            && *cost == row.cost
            && *currency == row.currency
            && (row.payment || *description == row.description)
    )
}

fn csv_net_balance(meta: &LunchMoneyTxMetadata) -> Option<Decimal> {
    match meta {
        LunchMoneyTxMetadata::Csv { net_balance, .. } => Some(*net_balance),
        _ => None,
    }
}

/// The user's share of an API-imported expense, if it could be `row`, dated
/// `days` away from it.
fn api_net_balance(
    meta: &LunchMoneyTxMetadata,
    user_id: u64,
    row: &Row,
    days: i64,
) -> Option<Decimal> {
    let LunchMoneyTxMetadata::Import { original, .. } = meta else {
        return None;
    };
    let LunchMoneyTxMetadataExpense {
        group_id,
        description,
        payment,
        cost,
        currency_code,
        date,
        users,
        ..
    } = original;
    let date = date.to_zoned(jiff::tz::TimeZone::UTC).date();

    let is_candidate = group_id.is_some()
        && *currency_code == row.currency
        && *cost == Some(row.cost)
        && *payment == row.payment
        && days_between(date, row.date) == days
        // The API describes every payment as just "Payment".
        && (row.payment || parse::normalize_whitespace(description) == row.description);
    if !is_candidate {
        return None;
    }

    users
        .iter()
        .find(|u| u.user_id == user_id)
        .map(|u| u.net_balance)
}

fn days_between(a: jiff::civil::Date, b: jiff::civil::Date) -> i64 {
    a.duration_since(b).as_hours().abs() / 24
}

/// Match every item against the existing transactions, one-to-one. All exact
/// passes run before any of the looser ones.
fn match_items(
    items: &mut [Item<'_>],
    txs: &[Transaction],
    files: &[ExportFile],
    user_id: u64,
) -> HashSet<TransactionId> {
    let mut consumed = HashSet::new();

    match_pass(
        items,
        txs,
        &mut consumed,
        |item, meta| {
            is_same_csv_row(meta, &files[item.file].slug, item.row)
                && csv_net_balance(meta) == Some(item.row.net)
        },
        |_| Outcome::Csv,
    );
    // Closest dates first.
    for days in 0..=1 {
        match_pass(
            items,
            txs,
            &mut consumed,
            |item, meta| api_net_balance(meta, user_id, item.row, days) == Some(item.row.net),
            Outcome::Api,
        );
    }
    match_pass(
        items,
        txs,
        &mut consumed,
        |item, meta| !item.row.payment && is_same_csv_row(meta, &files[item.file].slug, item.row),
        Outcome::CsvChanged,
    );
    for days in 0..=1 {
        match_pass(
            items,
            txs,
            &mut consumed,
            |item, meta| {
                !item.row.payment && api_net_balance(meta, user_id, item.row, days).is_some()
            },
            Outcome::ApiChanged,
        );
    }

    consumed
}

fn resolve_category(
    row: &Row,
    force_category_id: Option<CategoryId>,
    resolved_categories: &HashMap<String, CategoryId>,
) -> Option<CategoryId> {
    if force_category_id.is_some() {
        return force_category_id;
    }
    if row.payment {
        return resolved_categories.get("Payment").copied();
    }
    if let Some(&id) = resolved_categories.get(&row.category) {
        return Some(id);
    }
    // The CSV only has the leaf name, and "Other" exists under several parents.
    if row.category == "Other" {
        return None;
    }
    let mut ids = resolved_categories
        .iter()
        .filter(|(key, _)| {
            key.rsplit_once(':')
                .is_some_and(|(_, leaf)| leaf == row.category)
        })
        .map(|(_, &id)| id);
    let first = ids.next()?;
    ids.all(|id| id == first).then_some(first)
}

/// FNV-1a, which (unlike `DefaultHasher`) is stable across toolchains.
fn fnv1a_64(bytes: &[u8]) -> u64 {
    bytes.iter().fold(0xcbf2_9ce4_8422_2325, |hash, &b| {
        (hash ^ u64::from(b)).wrapping_mul(0x0000_0100_0000_01b3)
    })
}

fn next_external_id(slug: &str, row: &Row, used: &mut HashSet<String>) -> ExternalId {
    let key = [
        slug,
        &row.date.to_string(),
        &row.cost.normalize().to_string(),
        row.currency.as_str(),
        if row.payment { "payment" } else { "expense" },
        if row.payment { "" } else { &row.description },
    ]
    .join("\x1f");
    let hash = fnv1a_64(key.as_bytes());

    let mut n = 0;
    loop {
        let id = format!("splitwise_csv_{hash:016x}_{n}");
        if used.insert(id.clone()) {
            return ExternalId::Other(id);
        }
        n += 1;
    }
}

fn csv_metadata(slug: &str, row: &Row) -> LunchMoneyTxMetadata {
    LunchMoneyTxMetadata::Csv {
        group: slug.to_string(),
        date: row.date,
        description: row.description.clone(),
        category: row.category.clone(),
        payment: row.payment,
        cost: row.cost,
        currency: row.currency.clone(),
        net_balance: row.net,
    }
}

fn default_display_name(slug: &str) -> String {
    slug.split('-')
        .filter(|word| !word.is_empty())
        .map(|word| {
            let mut chars = word.chars();
            chars
                .next()
                .map(|c| c.to_uppercase().chain(chars).collect::<String>())
                .unwrap_or_default()
        })
        .collect::<Vec<_>>()
        .join(" ")
}

pub(crate) async fn run_import(
    ctx: &crate::AppContext,
    args: crate::cli::ImportArgs,
) -> anyhow::Result<()> {
    let crate::cli::ImportArgs {
        export_files,
        group_name,
        tag,
        force_category,
        no_loan_tag,
        prune,
    } = args;
    let lm_client = &ctx.lunch_money;
    let user_id = ctx.config.splitwise.user_id;

    if group_name.is_some() && export_files.len() > 1 {
        anyhow::bail!("--group-name can only be used when importing a single file");
    }

    // Parse and validate everything before making any network call.
    let mut files: Vec<ExportFile> = Vec::new();
    for path in &export_files {
        let file = parse::parse_export_file(path, ctx.config.splitwise.csv_name.as_deref())?;
        if let Some(other) = files.iter().find(|f| f.slug == file.slug) {
            anyhow::bail!(
                "'{}' and '{}' are exports of the same group; import only one of them",
                other.path.display(),
                file.path.display()
            );
        }
        files.push(file);
    }

    let dry_run_suffix = if ctx.dry_run {
        format!(" {STYLE_WARNING}[DRY RUN]{STYLE_WARNING:#}")
    } else {
        "".to_string()
    };
    println! {};
    println! { "{STYLE_HEADER}⚡ Splitwise CSV Import to Lunch Money{}{STYLE_HEADER:#}", dry_run_suffix };
    println! { "{STYLE_DIM}──────────────────────────────────────────────────{STYLE_DIM:#}" };

    let manual_accounts = lm_client.fetch_manual_accounts().await?;
    let target_accounts =
        crate::commands::resolve_target_accounts(&manual_accounts, &ctx.config.custom_accounts);
    verify_target_accounts(&target_accounts, &manual_accounts)?;

    let mut items: Vec<Item<'_>> = files
        .iter()
        .enumerate()
        .flat_map(|(file, f)| {
            f.rows
                .iter()
                .filter(|row| !row.net.is_zero())
                .map(move |row| Item {
                    file,
                    row,
                    outcome: Outcome::New,
                })
        })
        .collect();

    if let Some(item) = items
        .iter()
        .find(|item| !target_accounts.contains_key(&item.row.currency))
    {
        anyhow::bail!(
            "No manual account configured for currency '{}'.\n\
            Please set up an active 'Splitwise {}' manual account in Lunch Money or configure [splitwise.custom_accounts].",
            item.row.currency,
            item.row.currency
        );
    }

    let file_accounts: HashMap<Currency, ManualAccountId> = target_accounts
        .iter()
        .filter(|(currency, _)| {
            files
                .iter()
                .any(|f| f.balances.iter().any(|(c, _)| c == *currency))
        })
        .map(|(currency, &id)| (currency.clone(), id))
        .collect();
    let today = jiff::Timestamp::now()
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();
    let end_date = items
        .iter()
        .map(|item| item.row.date)
        .fold(today, |a, b| a.max(b));
    let mut txs = fetch_lunch_money_transactions(FetchLunchMoneyTransactionsArgs {
        lm_client,
        target_accounts: &file_accounts,
        manual_accounts: &manual_accounts,
        start_date_str: "2000-01-01",
        end_date_str: &end_date.to_string(),
    })
    .await?;
    // Currencies may share an account, and the matching order should be stable.
    txs.sort_by_key(|t| (t.date, t.id));
    txs.dedup_by_key(|t| t.id);

    let ResolvedCategories {
        resolved_categories,
        mut lm_category_names,
    } = resolve_categories(lm_client, &ctx.config).await?;
    let force_category_id = match &force_category {
        Some(fc) => Some(resolve_force_category(lm_client, fc, &mut lm_category_names).await?),
        None => None,
    };

    let consumed = match_items(&mut items, &txs, &files, user_id);

    let mut plan = SyncPlan {
        inserts: Vec::new(),
        updates: Vec::new(),
        deletes: Vec::new(),
        tags_to_create: Vec::new(),
    };
    let mut warnings: Vec<String> = Vec::new();
    let mut sw_expense_categories: HashMap<ExternalId, Option<(u32, String)>> = HashMap::new();

    let (mut tag_id, mut loan_tag_id) = (None, None);
    if items.iter().any(|i| matches!(i.outcome, Outcome::New)) {
        let loan_tag_name = if no_loan_tag {
            None
        } else {
            ctx.config.sync.loan_tag.as_deref()
        };
        let PlannedTags {
            tag_id: planned_tag_id,
            loan_tag_id: planned_loan_tag_id,
            backdated_tag_id: _,
            updated_tag_id: _,
            orphaned_tag_id: _,
            tags_to_create,
        } = plan_tags(
            lm_client,
            ctx.dry_run,
            tag.as_deref(),
            loan_tag_name,
            None,
            None,
            None,
        )
        .await?;
        (tag_id, loan_tag_id) = (planned_tag_id, planned_loan_tag_id);
        plan.tags_to_create = tags_to_create;
    }

    let mut used_external_ids: HashSet<String> = txs
        .iter()
        .filter_map(|t| t.external_id.as_ref().map(ToString::to_string))
        .collect();
    let mut unresolved_categories: Vec<&str> = Vec::new();
    let mut inserted_payments: Vec<&Row> = Vec::new();

    for item in &items {
        let file = &files[item.file];
        let row = item.row;
        match item.outcome {
            Outcome::Csv | Outcome::Api(_) => {}
            Outcome::ApiChanged(idx) => {
                warnings.push(format!(
                    "{} '{}' was imported through the API (transaction {}) with a different share than the {:.2} {} in the export. Not modifying it.",
                    row.date, row.description, txs[idx].id, row.net, row.currency
                ));
            }
            Outcome::CsvChanged(idx) => {
                let t = &txs[idx];
                if t.is_split_parent == Some(true) {
                    warnings.push(format!(
                        "{} '{}' changed to {:.2} {}, but transaction {} has been split. Update it by hand.",
                        row.date, row.description, row.net, row.currency, t.id
                    ));
                    continue;
                }
                if let Some(ext_id) = &t.external_id {
                    sw_expense_categories.insert(ext_id.clone(), Some((0, row.category.clone())));
                }
                plan.updates.push(
                    UpdateObject::builder()
                        .id(t.id)
                        .date(t.date)
                        .amount(row.net)
                        .currency(row.currency.clone())
                        .payee(t.payee.clone())
                        .notes(t.notes.clone().unwrap_or_default())
                        .custom_metadata(csv_metadata(&file.slug, row))
                        .build(),
                );
            }
            Outcome::New => {
                let category_id = resolve_category(row, force_category_id, &resolved_categories);
                if category_id.is_none() && !unresolved_categories.contains(&row.category.as_str())
                {
                    unresolved_categories.push(&row.category);
                }

                let mut tag_ids: Vec<_> = tag_id.into_iter().collect();
                if row.net > Decimal::ZERO {
                    tag_ids.extend(loan_tag_id);
                }

                let external_id = next_external_id(&file.slug, row, &mut used_external_ids);
                sw_expense_categories.insert(external_id.clone(), Some((0, row.category.clone())));

                let display_name = group_name
                    .clone()
                    .unwrap_or_else(|| default_display_name(&file.slug));
                plan.inserts.push(
                    InsertObject::builder()
                        .date(row.date)
                        .amount(row.net)
                        .currency(row.currency.clone())
                        .payee(format!("Splitwise - {}", display_name))
                        .notes(row.description.clone())
                        .external_id(external_id)
                        .manual_account_id(target_accounts[&row.currency])
                        .status(TransactionStatus::Unreviewed)
                        .maybe_tag_ids((!tag_ids.is_empty()).then_some(tag_ids))
                        .maybe_category_id(category_id)
                        .custom_metadata(csv_metadata(&file.slug, row))
                        .build(),
                );
                if row.payment {
                    inserted_payments.push(row);
                }
            }
        }
    }

    for category in unresolved_categories {
        warnings.push(format!(
            "No Lunch Money category mapped for Splitwise category '{}'; inserting without a category.",
            category
        ));
    }

    // Earlier imports which the export no longer accounts for.
    for (file_idx, file) in files.iter().enumerate() {
        for t in &txs {
            let Some(LunchMoneyTxMetadata::Csv {
                group, category, ..
            }) = metadata(t)
            else {
                continue;
            };
            if *group != file.slug || consumed.contains(&t.id) {
                continue;
            }
            let summary = format!(
                "Transaction {} ({}, {:.2} {}, '{}') was imported from '{}' but is no longer in the export.",
                t.id,
                t.date,
                t.amount,
                t.currency,
                t.notes.as_deref().unwrap_or(""),
                file.slug
            );
            if t.is_split_parent == Some(true) {
                warnings.push(format!(
                    "{} It has been split, so handle it by hand.",
                    summary
                ));
            } else if prune {
                if let Some(ext_id) = &t.external_id {
                    sw_expense_categories.insert(ext_id.clone(), Some((0, category.clone())));
                }
                plan.deletes.push(t.clone());
            } else {
                warnings.push(format!("{} Use --prune to delete it.", summary));
            }
        }

        let api_group_ids: HashSet<u64> = items
            .iter()
            .filter(|item| item.file == file_idx)
            .filter_map(|item| match item.outcome {
                Outcome::Api(idx) | Outcome::ApiChanged(idx) => match metadata(&txs[idx]) {
                    Some(LunchMoneyTxMetadata::Import { original, .. }) => original.group_id,
                    _ => None,
                },
                _ => None,
            })
            .collect();
        if api_group_ids.len() != 1 {
            continue;
        }
        for t in &txs {
            let Some(LunchMoneyTxMetadata::Import { original, .. }) = metadata(t) else {
                continue;
            };
            if consumed.contains(&t.id)
                || !original
                    .group_id
                    .is_some_and(|id| api_group_ids.contains(&id))
            {
                continue;
            }
            warnings.push(format!(
                "Transaction {} ({}, {:.2} {}, '{}') was imported through the API for this group but matches nothing in '{}'. Not modifying it.",
                t.id, t.date, t.amount, t.currency, original.description, file.slug
            ));
        }
    }

    if let Some(&payment_category_id) = resolved_categories.get("Payment") {
        warnings.extend(
            find_uncategorized_settle_ups(FindSettleUpsArgs {
                lm_client,
                payments: &inserted_payments,
                target_accounts: &target_accounts,
                payment_category_id,
                lm_category_names: &lm_category_names,
            })
            .await?,
        );
    }

    for (file_idx, file) in files.iter().enumerate() {
        let count = |pred: fn(Outcome) -> bool| {
            items
                .iter()
                .filter(|item| item.file == file_idx && pred(item.outcome))
                .count()
        };
        let involved = count(|_| true);
        let via_csv = count(|o| matches!(o, Outcome::Csv));
        let via_api = count(|o| matches!(o, Outcome::Api(_) | Outcome::ApiChanged(_)));
        let balances = file
            .balances
            .iter()
            .map(|(currency, amount)| format!("{:.2} {}", amount, currency))
            .collect::<Vec<_>>()
            .join(", ");
        let display_name = group_name
            .clone()
            .unwrap_or_else(|| default_display_name(&file.slug));

        println! {};
        println! { "{STYLE_INFO}👥 Group:{STYLE_INFO:#} {} (exported {})", display_name, file.export_date };
        println! { "{STYLE_INFO}🧾 Rows:{STYLE_INFO:#} {} total, {} involving you, {} skipped", file.rows.len(), involved, file.rows.len() - involved };
        println! { "{STYLE_INFO}🔁 Already imported:{STYLE_INFO:#} {} via CSV, {} via API", via_csv, via_api };
        println! { "{STYLE_INFO}💰 Balance:{STYLE_INFO:#} {}", balances };
    }
    println! {};

    for warning in &warnings {
        println! { "⚠️  {STYLE_WARNING}Warning:{STYLE_WARNING:#} {}", warning };
    }
    if !warnings.is_empty() {
        println! {};
    }

    let lm_tx_categories = txs
        .iter()
        .map(|t| (t.id, (t.external_id.clone(), t.category_id)))
        .collect();
    print_and_log_sync_plan(PrintAndLogSyncPlanArgs {
        plan: &plan,
        dry_run: ctx.dry_run,
        lm_category_names: &lm_category_names,
        sw_expense_categories: &sw_expense_categories,
        sw_category_id_to_path: &HashMap::new(),
        lm_tx_categories: &lm_tx_categories,
        csv_path: None,
    })?;

    if !ctx.dry_run {
        apply_import_plan(lm_client, plan, &manual_accounts, &target_accounts).await?;
    }

    Ok(())
}

struct FindSettleUpsArgs<'a> {
    lm_client: &'a crate::api::lunch_money::Client,
    payments: &'a [&'a Row],
    target_accounts: &'a HashMap<Currency, ManualAccountId>,
    payment_category_id: CategoryId,
    lm_category_names: &'a HashMap<CategoryId, String>,
}

/// Look for the bank side of each new payment. Left in a spending category, it
/// would be counted on top of the expenses that the payment settles.
async fn find_uncategorized_settle_ups(args: FindSettleUpsArgs<'_>) -> anyhow::Result<Vec<String>> {
    let FindSettleUpsArgs {
        lm_client,
        payments,
        target_accounts,
        payment_category_id,
        lm_category_names,
    } = args;

    let (Some(first), Some(last)) = (
        payments.iter().map(|p| p.date).min(),
        payments.iter().map(|p| p.date).max(),
    ) else {
        return Ok(Vec::new());
    };
    let window = jiff::Span::new().days(SETTLE_UP_WINDOW_DAYS);

    println! { "  {STYLE_DIM}Looking for the bank side of new payments...{STYLE_DIM:#}" };
    let txs = lm_client
        .fetch_all_transactions(first.checked_sub(window)?, last.checked_add(window)?)
        .await?;

    let mut warnings = Vec::new();
    for payment in payments {
        // A positive net means the user paid, which is a positive (outgoing) amount.
        let expected = if payment.net > Decimal::ZERO {
            payment.cost
        } else {
            -payment.cost
        };
        let candidates = txs.iter().filter(|t| {
            !t.manual_account_id
                .is_some_and(|id| target_accounts.values().any(|&a| a == id))
                && !t.is_group_parent
                && t.is_split_parent != Some(true)
                && t.currency == payment.currency
                && t.amount == expected
                && days_between(t.date, payment.date) <= SETTLE_UP_WINDOW_DAYS
                && t.category_id != Some(payment_category_id)
        });
        for t in candidates {
            let category = t
                .category_id
                .and_then(|id| lm_category_names.get(&id).map(String::as_str))
                .unwrap_or("uncategorized");
            warnings.push(format!(
                "Transaction {} ({}, '{}', {:.2} {}, category: {}) looks like the other side of '{}'. Recategorize it to the Payment category, or it will be counted twice.",
                t.id, t.date, t.payee, t.amount, t.currency, category, payment.description
            ));
        }
    }
    Ok(warnings)
}

async fn apply_import_plan(
    lm_client: &crate::api::lunch_money::Client,
    mut plan: SyncPlan,
    manual_accounts: &[ManualAccount],
    target_accounts: &HashMap<Currency, ManualAccountId>,
) -> anyhow::Result<()> {
    // Amounts in loan accounts are stored with their sign inverted.
    for u in &mut plan.updates {
        if is_loan_account(manual_accounts, target_accounts[&u.currency]) {
            u.amount = -u.amount;
        }
    }
    for ins in &mut plan.inserts {
        if is_loan_account(manual_accounts, ins.manual_account_id) {
            ins.amount = -ins.amount;
        }
    }

    let delete_ids: Vec<TransactionId> = plan.deletes.iter().map(|t| t.id).collect();
    for chunk in delete_ids.chunks(500) {
        lm_client.delete_transactions(chunk).await?;
    }
    for chunk in plan.updates.chunks(500) {
        lm_client.update_transactions(chunk).await?;
    }
    for chunk in plan.inserts.chunks(500) {
        let response = lm_client.insert_transactions(chunk).await?;
        if response.skipped_duplicates.is_empty() {
            continue;
        }
        println! { "⚠️  {STYLE_WARNING}Warning:{STYLE_WARNING:#} Lunch Money skipped {} row(s) as duplicates:", response.skipped_duplicates.len() };
        for dup in &response.skipped_duplicates {
            let ins = &chunk[dup.request_transactions_index];
            println! { "   • {} '{}' {} (existing transaction {})", ins.date, ins.notes, ins.currency, dup.existing_transaction_id };
        }
    }
    Ok(())
}
