pub(crate) mod import;
pub(crate) mod init;
pub(crate) mod migrate;
pub(crate) mod query;
pub(crate) mod sync;
pub(crate) mod sync_balances;

use std::collections::HashMap;

use crate::style::*;

fn resolve_target_accounts(
    manual_accounts: &[crate::api::lunch_money::schema::ManualAccount],
    custom_accounts: &HashMap<
        crate::api::Currency,
        crate::api::lunch_money::schema::ManualAccountId,
    >,
) -> HashMap<crate::api::Currency, crate::api::lunch_money::schema::ManualAccountId> {
    let mut resolved = HashMap::new();

    // 1. Start with inferred accounts from the actual manual accounts in Lunch Money
    for acc in manual_accounts {
        if acc.status == crate::api::lunch_money::schema::AccountStatus::Active {
            for name in [&acc.name, acc.display_name.as_deref().unwrap_or("")] {
                if name.is_empty() {
                    continue;
                }
                let name_lower = name.to_ascii_lowercase();
                if let Some(suffix) = name_lower.strip_prefix("splitwise ") {
                    if suffix.len() == 3 && suffix.chars().all(|c| c.is_ascii_alphabetic()) {
                        let currency = crate::api::Currency::new(suffix);
                        resolved.insert(currency, acc.id);
                        break;
                    }
                }
            }
        }
    }

    // 2. Override with custom_accounts (takes precedence)
    for (curr, &id) in custom_accounts {
        resolved.insert(curr.clone(), id);
    }

    resolved
}

fn resolve_splitwise_payee(
    expense: &crate::api::splitwise::schema::Expense,
    user_id: u64,
    group_map: &HashMap<u64, String>,
) -> String {
    match expense.group_id {
        Some(gid) => group_map
            .get(&gid)
            .cloned()
            .unwrap_or_else(|| "Unknown Group".to_string()),
        None => expense
            .users
            .iter()
            .find(|u| u.user_id != user_id)
            .and_then(|u| u.user.as_ref())
            .map(|d| {
                format!(
                    "{} {}",
                    d.first_name.as_deref().unwrap_or(""),
                    d.last_name.as_deref().unwrap_or("")
                )
                .trim()
                .to_string()
            })
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| "Non-group".to_string()),
    }
}

fn format_group_balances(group: &crate::api::splitwise::schema::Group, user_id: u64) -> String {
    let mut parts = Vec::new();
    if let Some(members) = &group.members {
        if let Some(member) = members.iter().find(|m| m.id == user_id) {
            for bal in &member.balance {
                let amount = bal.amount;
                let currency = &bal.currency_code;
                let amount_str = format!("{:.2} {}", amount, currency);
                let styled = if amount.is_sign_negative() {
                    format!(
                        "{}{}{}",
                        STYLE_ERROR,
                        amount_str,
                        STYLE_ERROR.render_reset()
                    )
                } else if amount.is_zero() {
                    format!("{}{}{}", STYLE_DIM, amount_str, STYLE_DIM.render_reset())
                } else {
                    format!(
                        "{}{}{}",
                        STYLE_SUCCESS,
                        amount_str,
                        STYLE_SUCCESS.render_reset()
                    )
                };
                parts.push(styled);
            }
        }
    }
    if parts.is_empty() {
        format!("{}—{}", STYLE_DIM, STYLE_DIM.render_reset())
    } else {
        parts.join(", ")
    }
}

pub(crate) struct WindowBounds {
    pub start: String,
    pub end: String,
}

fn calculate_window_bounds(
    from_date: Option<jiff::civil::Date>,
    window_duration: jiff::SignedDuration,
) -> WindowBounds {
    let end_date = from_date.unwrap_or_else(|| {
        jiff::Timestamp::now()
            .to_zoned(jiff::tz::TimeZone::UTC)
            .date()
    });

    let start_date = (end_date
        .at(23, 59, 59, 999_999_999)
        .to_zoned(jiff::tz::TimeZone::UTC)
        .expect("valid datetime")
        .timestamp()
        - window_duration)
        .to_zoned(jiff::tz::TimeZone::UTC)
        .date();

    WindowBounds {
        start: start_date.to_string(),
        end: end_date.to_string(),
    }
}

pub(crate) struct MaxWidths {
    pub max_num_len: usize,
    pub max_currency_len: usize,
}

/// Computes the maximum width of the formatted numeric part and currency code
/// across a sequence of amounts and currencies.
pub(crate) fn compute_max_widths<'a, I>(items: I) -> MaxWidths
where
    I: IntoIterator<Item = (rust_decimal::Decimal, &'a crate::api::Currency)>,
{
    let mut max_num_len = 0;
    let mut max_currency_len = 0;
    for (amount, currency) in items {
        let num_len = format!("{:.2}", amount).len();
        if num_len > max_num_len {
            max_num_len = num_len;
        }
        let currency_len = currency.as_str().len();
        if currency_len > max_currency_len {
            max_currency_len = currency_len;
        }
    }
    MaxWidths {
        max_num_len,
        max_currency_len,
    }
}

/// Formats a decimal amount and a currency code into a padded string to align decimals and
/// currency codes vertically across table rows. The parameter `is_uninvolved` determines
/// whether to append a `*` suffix (for uninvolved Splitwise expenses) or a space character.
pub(crate) fn format_aligned_balance(
    amount: rust_decimal::Decimal,
    currency: &crate::api::Currency,
    max_num_len: usize,
    max_currency_len: usize,
    is_uninvolved: bool,
) -> String {
    let num_str = format!("{:.2}", amount);
    let padded_num = format!("{:>width$}", num_str, width = max_num_len);
    let padded_currency = format!(
        "{:<width$}",
        currency.to_uppercase(),
        width = max_currency_len
    );

    let currency_suffix = if is_uninvolved {
        format!("{}*", padded_currency)
    } else {
        format!("{} ", padded_currency)
    };

    format!("{} {}", padded_num, currency_suffix)
}

/// Formats a decimal amount and a currency code into a styled and aligned terminal string.
pub(crate) fn format_colored_balance(
    amount: rust_decimal::Decimal,
    currency: &crate::api::Currency,
    max_num_len: usize,
    max_currency_len: usize,
    is_dimmed: bool,
) -> String {
    let style = if is_dimmed {
        STYLE_DIM
    } else if amount.is_sign_negative() {
        STYLE_ERROR
    } else if amount.is_zero() {
        STYLE_DIM
    } else {
        STYLE_SUCCESS
    };
    let plain = format_aligned_balance(amount, currency, max_num_len, max_currency_len, is_dimmed);
    format!("{}{}{:#}", style, plain, style)
}

pub(crate) fn resolve_group(
    groups: &[crate::api::splitwise::schema::Group],
    input: &str,
) -> anyhow::Result<crate::api::splitwise::schema::Group> {
    let input_trimmed = input.trim();
    let parsed_id = input_trimmed.parse::<u64>().ok();

    // 1. Search for exact matches (by ID or exact name) in real groups
    let mut exact_matches = Vec::new();
    for g in groups {
        let matches_id = parsed_id == Some(g.id);
        let matches_name = g.name == input_trimmed;
        if matches_id || matches_name {
            exact_matches.push(g.clone());
        }
    }

    if exact_matches.len() > 1 {
        let mut msg = format!("Multiple groups found matching \"{}\":\n", input_trimmed);
        for g in &exact_matches {
            msg.push_str(&format!("  - ID: {} (Name: \"{}\")\n", g.id, g.name));
        }
        msg.push_str("Please specify the group by its ID to resolve ambiguity.");
        anyhow::bail!("{}", msg);
    }

    if exact_matches.len() == 1 {
        return Ok(exact_matches[0].clone());
    }

    // 2. Fallback to synthetic non-group if input is "0" or "non-group"
    if input_trimmed == "0" || input_trimmed == "non-group" {
        return Ok(crate::api::splitwise::schema::Group {
            id: 0,
            name: "Non-group".to_string(),
            updated_at: jiff::Timestamp::from_second(0).unwrap(), // dummy timestamp
            members: None,
        });
    }

    // 3. Not found
    anyhow::bail!("No Splitwise group found matching \"{}\".", input_trimmed)
}

pub(crate) fn resolve_person(
    friends: &[crate::api::splitwise::schema::Friend],
    input: &str,
) -> anyhow::Result<crate::api::splitwise::schema::Friend> {
    let input_trimmed = input.trim();
    let parsed_id = input_trimmed.parse::<u64>().ok();

    // Search for matches by ID, email, first name, or full name
    let mut exact_matches = Vec::new();
    for f in friends {
        let matches_id = parsed_id == Some(f.id);
        let matches_email =
            f.email.as_deref().map(|e| e.to_lowercase()) == Some(input_trimmed.to_lowercase());

        let full_name = match &f.last_name {
            Some(last) => format!("{} {}", f.first_name, last),
            None => f.first_name.clone(),
        };
        let matches_name = full_name.to_lowercase() == input_trimmed.to_lowercase()
            || f.first_name.to_lowercase() == input_trimmed.to_lowercase();

        if matches_id || matches_email || matches_name {
            exact_matches.push(f.clone());
        }
    }

    if exact_matches.len() > 1 {
        let mut msg = format!("Multiple people found matching \"{}\":\n", input_trimmed);
        for f in &exact_matches {
            let email_str = f.email.as_deref().unwrap_or("no email");
            let full_name = match &f.last_name {
                Some(last) => format!("{} {}", f.first_name, last),
                None => f.first_name.clone(),
            };
            msg.push_str(&format!(
                "  - ID: {} (Name: \"{}\", Email: \"{}\")\n",
                f.id, full_name, email_str
            ));
        }
        msg.push_str("Please specify the person by their ID to resolve ambiguity.");
        anyhow::bail!("{}", msg);
    }

    if exact_matches.len() == 1 {
        return Ok(exact_matches[0].clone());
    }

    anyhow::bail!("No Splitwise person found matching \"{}\".", input_trimmed)
}

pub(crate) fn format_person_balances(
    person: &crate::api::splitwise::schema::Friend,
    _user_id: u64,
) -> String {
    let mut parts = Vec::new();
    for bal in &person.balance {
        let amount = bal.amount;
        let currency = &bal.currency_code;
        let amount_str = format!("{:.2} {}", amount, currency);
        let styled = if amount.is_sign_negative() {
            format!(
                "{}{}{}",
                STYLE_ERROR,
                amount_str,
                STYLE_ERROR.render_reset()
            )
        } else if amount.is_zero() {
            format!("{}{}{}", STYLE_DIM, amount_str, STYLE_DIM.render_reset())
        } else {
            format!(
                "{}{}{}",
                STYLE_SUCCESS,
                amount_str,
                STYLE_SUCCESS.render_reset()
            )
        };
        parts.push(styled);
    }
    if parts.is_empty() {
        format!("{}—{}", STYLE_DIM, STYLE_DIM.render_reset())
    } else {
        parts.join(", ")
    }
}
