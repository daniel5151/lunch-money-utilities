//! A domain-specific wrapper around the generic `lunch_money` client.
//!
//! While the underlying `lunch_money` library is generic and relies heavily on
//! `Option` fields to support a variety of API use cases, the CLI application
//! requires a stricter, fully-specified schema (e.g., non-optional payees, currencies,
//! and manual account IDs).
//!
//! This module provides a strict `Client` wrapper and custom, non-optional types
//! (like `TransactionQuery`, `InsertObject`, and `UpdateObject`) to preserve downstream
//! developer ergonomics. The wrapper maps these strict types into the library's optional
//! equivalents at the boundary.

use lunch_money::core::Currency;
use lunch_money::core::ManualAccountId;
use lunch_money::core::TagId;
use lunch_money::core::TransactionId;
use rust_decimal::Decimal;

use crate::api::ExternalId;
use crate::metadata::LunchMoneyTxMetadata;

#[derive(Clone)]
pub struct Client(lunch_money::client::Client);

#[derive(bon::Builder, serde::Serialize, Debug, Clone)]
pub struct TransactionQuery {
    pub start_date: String,
    pub end_date: String,
    pub manual_account_id: ManualAccountId,
    pub limit: Option<u32>,
    pub include_group_children: Option<bool>,
    pub include_split_parents: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub include_metadata: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tag_id: Option<TagId>,
}

impl Client {
    pub fn new(
        http: reqwest::Client,
        api_key: String,
        retry: lunch_money::client::TooManyRequestsPolicy,
    ) -> Self {
        Self(lunch_money::client::Client::new(http, api_key, retry))
    }

    pub async fn fetch_manual_accounts(&self) -> anyhow::Result<Vec<schema::ManualAccount>> {
        self.0.fetch_manual_accounts().await
    }

    pub async fn fetch_transactions(
        &self,
        query: &TransactionQuery,
        auto_paginate: bool,
    ) -> anyhow::Result<Vec<schema::Transaction>> {
        let lib_query = lunch_money::transactions::query_params::TransactionQuery::builder()
            .start_date(query.start_date.clone())
            .end_date(query.end_date.clone())
            .manual_account_id(query.manual_account_id)
            .maybe_limit(query.limit)
            .maybe_include_group_children(query.include_group_children)
            .maybe_include_split_parents(query.include_split_parents)
            .maybe_include_metadata(query.include_metadata)
            .maybe_tag_id(query.tag_id)
            .build();
        Ok(self
            .0
            .fetch_transactions(&lib_query, auto_paginate)
            .await?
            .transactions)
    }

    /// Fetch every transaction in a date range across all accounts, including
    /// transaction group children.
    pub async fn fetch_all_transactions(
        &self,
        start_date: jiff::civil::Date,
        end_date: jiff::civil::Date,
    ) -> anyhow::Result<Vec<schema::Transaction>> {
        let query = lunch_money::transactions::query_params::TransactionQuery::builder()
            .start_date(start_date.to_string())
            .end_date(end_date.to_string())
            .limit(1000)
            .include_group_children(true)
            .build();
        Ok(self.0.fetch_transactions(&query, true).await?.transactions)
    }

    pub async fn fetch_transaction_by_id(
        &self,
        id: TransactionId,
    ) -> anyhow::Result<Option<schema::Transaction>> {
        self.0.fetch_transaction_by_id(id).await
    }

    pub async fn fetch_categories(
        &self,
        format: Option<&str>,
    ) -> anyhow::Result<Vec<schema::Category>> {
        let query = lunch_money::categories::query_params::CategoryQuery::builder()
            .maybe_format(format.map(|f| f.to_string()))
            .build();
        self.0.fetch_categories(&query).await
    }

    pub async fn fetch_tags(&self) -> anyhow::Result<Vec<schema::Tag>> {
        self.0.fetch_tags().await
    }

    pub async fn create_tag(
        &self,
        name: &str,
        description: Option<&str>,
    ) -> anyhow::Result<schema::Tag> {
        self.0.create_tag(name, description).await
    }

    pub async fn insert_transactions(
        &self,
        txs: &[schema::InsertObject],
    ) -> anyhow::Result<schema::InsertTransactionsResponse> {
        let lib_txs: Vec<
            lunch_money::transactions::schemas::InsertObject<LunchMoneyTxMetadata, ExternalId>,
        > = txs
            .iter()
            .map(|tx| {
                lunch_money::transactions::schemas::InsertObject::builder()
                    .date(tx.date)
                    .amount(tx.amount)
                    .currency(tx.currency.clone())
                    .payee(tx.payee.clone())
                    .notes(tx.notes.clone())
                    .external_id(tx.external_id.clone())
                    .manual_account_id(tx.manual_account_id)
                    .status(tx.status)
                    .maybe_tag_ids(tx.tag_ids.clone())
                    .maybe_category_id(tx.category_id)
                    .maybe_custom_metadata(tx.custom_metadata.clone())
                    .build()
            })
            .collect();
        self.0.insert_transactions(&lib_txs).await
    }

    pub async fn update_transactions(&self, txs: &[schema::UpdateObject]) -> anyhow::Result<()> {
        let lib_txs: Vec<
            lunch_money::transactions::schemas::UpdateObject<LunchMoneyTxMetadata, ExternalId>,
        > = txs
            .iter()
            .map(|tx| {
                lunch_money::transactions::schemas::UpdateObject::builder()
                    .id(tx.id)
                    .date(tx.date)
                    .amount(tx.amount)
                    .currency(tx.currency.clone())
                    .payee(tx.payee.clone())
                    .notes(tx.notes.clone())
                    .maybe_additional_tag_ids(tx.additional_tag_ids.clone())
                    .maybe_external_id(tx.external_id.clone())
                    .maybe_custom_metadata(tx.custom_metadata.clone())
                    .build()
            })
            .collect();
        self.0.update_transactions(&lib_txs).await
    }

    pub async fn delete_transactions(&self, ids: &[TransactionId]) -> anyhow::Result<()> {
        self.0.delete_transactions(ids).await
    }

    pub async fn update_manual_account(
        &self,
        id: ManualAccountId,
        balance: Decimal,
    ) -> anyhow::Result<()> {
        self.0.update_manual_account(id, balance).await
    }
}

pub mod schema {
    use super::*;

    pub type Transaction =
        lunch_money::transactions::schemas::Transaction<MaybeLunchMoneyTxMetadata, ExternalId>;
    pub type InsertTransactionsResponse =
        lunch_money::transactions::schemas::InsertTransactionsResponse<
            MaybeLunchMoneyTxMetadata,
            ExternalId,
        >;

    pub use lunch_money::categories::schemas::Category;
    pub use lunch_money::core::CategoryId;
    pub use lunch_money::core::ManualAccountId;
    pub use lunch_money::core::TagId;
    pub use lunch_money::core::TransactionId;
    pub use lunch_money::manual_accounts::schemas::AccountStatus;
    pub use lunch_money::manual_accounts::schemas::AccountType;
    pub use lunch_money::manual_accounts::schemas::ManualAccount;
    pub use lunch_money::tags::schemas::Tag;
    pub use lunch_money::transactions::schemas::TransactionStatus;

    pub use crate::metadata::LunchMoneyTxMetadata;
    pub use crate::metadata::MaybeLunchMoneyTxMetadata;

    #[derive(bon::Builder, serde::Serialize, Clone, Debug)]
    pub struct InsertObject {
        pub date: jiff::civil::Date,
        pub amount: Decimal,
        pub currency: Currency,
        pub payee: String,
        pub notes: String,
        pub external_id: ExternalId,
        pub manual_account_id: ManualAccountId,
        pub status: TransactionStatus,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub tag_ids: Option<Vec<TagId>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub category_id: Option<CategoryId>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub custom_metadata: Option<LunchMoneyTxMetadata>,
    }

    #[derive(bon::Builder, serde::Serialize, Clone, Debug)]
    pub struct UpdateObject {
        pub id: TransactionId,
        pub date: jiff::civil::Date,
        pub amount: Decimal,
        pub currency: Currency,
        pub payee: String,
        pub notes: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub custom_metadata: Option<LunchMoneyTxMetadata>,
        #[serde(skip_serializing_if = "Option::is_none")]
        pub additional_tag_ids: Option<Vec<TagId>>,
        #[serde(skip_serializing_if = "Option::is_none")]
        #[expect(clippy::option_option)]
        pub external_id: Option<Option<ExternalId>>,
    }
}
