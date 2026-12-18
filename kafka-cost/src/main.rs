use std::{collections::HashMap, env, io::IsTerminal};

use chrono::{Datelike, NaiveDate, Utc};
use color_eyre::eyre::{Context, Result, anyhow, bail};
use futures_util::future::try_join_all;
use gcloud_bigquery::{
    client::{Client, ClientConfig},
    http::{
        bigquery_table_client::BigqueryTableClient,
        job::query::QueryRequest,
        table::{Table, TableFieldSchema, TableFieldType, TableSchema},
        tabledata::insert_all::{InsertAllRequest, Row},
    },
    storage::row::Row as ReadRow,
};
use serde::Serialize;
use tracing::{info, level_filters::LevelFilter, warn};
use tracing_subscriber::{
    EnvFilter, Registry, filter, prelude::__tracing_subscriber_SubscriberExt,
    util::SubscriberInitExt,
};

mod aiven;
use crate::aiven::AivenApiKafkaTopic;
use aiven::{AivenApiInvoiceLine, AivenInvoice, KafkaInvoiceLineCostType};

/// Returns (starting_date, ending_date) covering from the month after `from`
/// (format: "YYYY-MM") through the last day of the current month.
fn invoice_date_range(from: &str) -> Result<(String, String)> {
    let start = NaiveDate::parse_from_str(&format!("{from}-01"), "%Y-%m-%d")?
        .checked_add_months(chrono::Months::new(1))
        .ok_or_else(|| color_eyre::eyre::eyre!("date overflow computing start date"))?;
    let now = Utc::now().date_naive();
    let end = NaiveDate::from_ymd_opt(now.year(), now.month(), 1)
        .ok_or_else(|| color_eyre::eyre::eyre!("failed to compute current month start"))?
        .checked_add_months(chrono::Months::new(1))
        .ok_or_else(|| color_eyre::eyre::eyre!("date overflow computing end date"))?
        .pred_opt()
        .ok_or_else(|| color_eyre::eyre::eyre!("date underflow computing last day"))?;
    Ok((start.format("%Y-%m-%d").to_string(), end.format("%Y-%m-%d").to_string()))
}

pub fn init_tracing_subscriber() -> Result<()> {
    use tracing_subscriber::fmt as layer_fmt;

    let (we_shall_not_json, we_shall_json) = if std::io::stdout().is_terminal() {
        (Some(layer_fmt::layer().compact()), None)
    } else {
        (None, Some(layer_fmt::layer().json().flatten_event(true)))
    };

    let env_filter = EnvFilter::builder()
        .with_default_directive(LevelFilter::INFO.into())
        .from_env();
    let (we_got_valid_log_env, we_got_no_valid_log_env) = env_filter.map_or_else(
        |_| {
            (
                None,
                Some(filter::Targets::new().with_default(LevelFilter::INFO)),
            )
        },
        |log_level| (Some(log_level), None),
    );
    Registry::default()
        .with(we_shall_not_json)
        .with(we_shall_json)
        .with(we_got_valid_log_env)
        .with(we_got_no_valid_log_env)
        .try_init()?;

    // This check is down here because log framework gets set/configured first in previous statement
    if let Ok(log_value) = env::var("RUST_LOG") {
        let rust_log_set_to_invalid_syntax = EnvFilter::try_from_default_env().is_err();
        if rust_log_set_to_invalid_syntax {
            warn!("Invalid syntax in found env var `RUST_LOG`: {}", log_value);
        }
    }

    Ok(())
}

const USER_AGENT: &str = "nais.io-kafka-cost";

fn client() -> Result<reqwest::Client> {
    reqwest::Client::builder()
        .https_only(true)
        .user_agent(USER_AGENT)
        .build()
        .map_err(color_eyre::eyre::Error::msg)
}

#[derive(Debug, Clone)]
pub struct Cfg {
    pub aiven_api_token: String,
    pub org_id: String,
    pub project_filter: Option<String>,
    pub bigquery_project_id: String,
    pub bigquery_dataset: String,
    pub bigquery_table: String,
}

impl Cfg {
    fn new() -> Self {
        Self {
            // Aiven stuff
            aiven_api_token: std::env::var("AIVEN_API_TOKEN").expect("AIVEN_API_TOKEN env var"),
            org_id: std::env::var("AIVEN_ORG_ID").expect("AIVEN_ORG_ID env var"),
            project_filter: std::env::var("AIVEN_PROJECT_FILTER").ok(),
            // BQ stuff
            bigquery_project_id: std::env::var("BIGQUERY_PROJECT_ID")
                .unwrap_or_else(|_| "nais-io".into()),
            bigquery_dataset: std::env::var("BIGQUERY_DATASET")
                .unwrap_or_else(|_| "aiven_cost_regional".into()),
            bigquery_table: std::env::var("BIGQUERY_TABLE")
                .unwrap_or_else(|_| "kafka_cost".into()),
        }
    }
}

#[tokio::main]
async fn main() -> Result<()> {
    init_tracing_subscriber()?;
    info!("started kafka-cost");
    let cfg = Cfg::new();
    let aiven_client = client()?;

    let (config, _) = ClientConfig::new_with_auth()
        .await
        .wrap_err_with(|| format!("Failed to get GCP credentials"))?;
    let bigquery_client = Client::new(config).await?;
    let paid_invoices: Vec<TeamKafkaTopicsUsage> =
        get_rows_in_bigquery_table(&cfg, &bigquery_client)
            .await?
            .into_iter()
            .filter(|r| r.status == "paid")
            .collect();

    info!("Next we are finding the latest paid invoice line in BigQuery");
    let latest_date_string = {
        let relevant = paid_invoices.iter().filter(|r| {
            cfg.project_filter
                .as_ref()
                .map_or(true, |filter| &r.project_name == filter)
        });
        relevant
            .fold("2025-01", |current_oldest, current_invoice| {
                let current_invoice_date = &current_invoice.date;
                if **current_invoice_date > *current_oldest {
                    return current_invoice_date;
                }
                current_oldest
            })
            .to_owned()
    };
    info!(
        "Latest paid invoice date in BigQuery{}: {}",
        cfg.project_filter.as_ref().map_or(String::new(), |f| format!(" for project '{f}'")),
        latest_date_string
    );

    info!("Fetching invoices");
    let (starting_date, ending_date) = invoice_date_range(&latest_date_string)?;
    info!("Fetching invoices from {starting_date} to {ending_date}");
    let invoices =
        AivenInvoice::from_aiven_api(&aiven_client, &cfg, &starting_date, &ending_date).await?;
    info!("Collected {} invoice(s) in total", invoices.len());

    let (kafka_base_cost_lines, kafka_base_tiered_storage_lines) =
        extract(&aiven_client, &cfg, invoices).await?;
    let data = transform(&kafka_base_cost_lines, &kafka_base_tiered_storage_lines)?;

    load(&cfg, &bigquery_client, data).await?;

    info!("kafka-cost completed successfully");
    Ok(())
}

async fn get_rows_in_bigquery_table(
    cfg: &Cfg,
    bigquery_client: &Client,
) -> Result<Vec<TeamKafkaTopicsUsage>> {
    info!("Fetching rows from BigQuery table: {}", cfg.bigquery_table);
    let table_reference = gcloud_bigquery::http::table::TableReference {
        project_id: cfg.bigquery_project_id.clone(),
        dataset_id: cfg.bigquery_dataset.clone(),
        table_id: cfg.bigquery_table.clone(),
    };
    let mut reader = bigquery_client
        .read_table::<ReadRow>(&table_reference, None)
        .await
        .wrap_err_with(|| {
            format!(
                "Failed to read BigQuery table {}.{}.{}",
                cfg.bigquery_project_id, cfg.bigquery_dataset, cfg.bigquery_table
            )
        })?;
    let mut rows = Vec::new();
    while let Some(row) = reader.next().await? {
        let project_name = row.column::<String>(0)?;
        let environment = row.column::<String>(1)?;
        let team = row.column::<String>(2)?;
        let service = row.column::<String>(3)?;
        let status = row.column::<String>(4)?;
        let service_name = row.column::<String>(5)?;
        let tenant = row.column::<String>(6)?;
        let cost = row.column::<String>(7)?;
        let date = row.column::<String>(8)?;
        rows.push(TeamKafkaTopicsUsage {
            project_name,
            environment,
            team,
            service,
            status,
            service_name,
            tenant,
            cost: cost.to_string(),
            date,
            ..Default::default()
        });
    }
    Ok(rows)
}

/// Splits invoice lines into those with complete billing tags and those
/// without. Untagged services can't be attributed to a team, and are skipped
/// with a warning rather than failing the whole run: some Aiven projects are
/// created by hand outside our control, and one missing tag shouldn't block
/// cost data for everyone else.
fn split_untagged(
    lines: Vec<AivenApiInvoiceLine>,
) -> (Vec<AivenApiInvoiceLine>, Vec<AivenApiInvoiceLine>) {
    lines.into_iter().partition(|k| {
        k.tags
            .as_ref()
            .is_some_and(|t| !t.tenant.is_empty() && !t.environment.is_empty())
    })
}

async fn extract(
    aiven_client: &reqwest::Client,
    cfg: &Cfg,
    invoices: Vec<AivenInvoice>,
) -> Result<(Vec<AivenApiInvoiceLine>, Vec<AivenApiInvoiceLine>)> {
    info!(
        "Processing {} invoice(s)",
        invoices.len()
    );

    info!("Getting invoice lines for kafka");
    let mut kafka_invoice_lines: Vec<AivenApiInvoiceLine> =
        try_join_all(invoices.iter().map(|invoice| {
            AivenApiInvoiceLine::from_aiven_api(aiven_client, cfg, &invoice.id, &invoice.state)
        }))
        .await?
        .into_iter()
        .flatten()
        .collect();

    if let Some(ref filter) = cfg.project_filter {
        info!("Filtering kafka invoice lines to project '{filter}'");
        kafka_invoice_lines.retain(|l| l.project_name == *filter);
    }

    let (kafka_invoice_lines, untagged) = split_untagged(kafka_invoice_lines);
    if !untagged.is_empty() {
        let mut skipped: Vec<String> = untagged
            .iter()
            .map(|k| format!("{}/{}", k.project_name, k.service_name))
            .collect();
        skipped.sort();
        skipped.dedup();
        warn!(
            "Skipping Kafka service(s) missing billing tags (billing:tenant, billing:environment): {} — their costs will not be attributed to any team",
            skipped.join(", ")
        );
    }

    let kafka_tiered_storage_cost_invoice_lines: Vec<_> = kafka_invoice_lines
        .iter()
        .filter(|&i| i.cost_type == KafkaInvoiceLineCostType::TieredStorage)
        .cloned()
        .collect();

    if !kafka_tiered_storage_cost_invoice_lines.iter().all(|k1| {
        kafka_invoice_lines
            .iter()
            .any(|k2| k2.service_name == k1.service_name && k1.project_name == k2.project_name)
    }) {
        bail!("Unable to find kafka instance that tiered storage line belongs to");
    }

    info!("Fetching topics per kafka invoice line");
    // There's a bunch of suspicious try_join_alls in this codebase, they should probably be chunked
    // or limited concurrency rather than a herd of 1000 threads hitting aiven.
    let res = (
        try_join_all(
            kafka_invoice_lines
                .clone()
                .into_iter()
                .map(|kafka_instance| {
                    kafka_instance.populate_with_topics_from_aiven_api(aiven_client, cfg)
                }),
        )
        .await?,
        kafka_tiered_storage_cost_invoice_lines,
    );

    Ok(res)
}

#[derive(Hash, Eq, PartialEq, Debug, Clone)]
struct TenantEnv {
    tenant: String,
    environment: String,
    project_name: String,
}

type TeamName = String;
struct KafkaInstance {
    service_name: String,
    base_cost: f64,
    aggregate_data_usage: DataUsage,
    invoice_state: String,
    teams: HashMap<TeamName, DataUsage>,
    year_month: String,
    days_in_month: u8,
}

#[derive(Debug, Default, Clone)]
struct DataUsage {
    base_size: f64,
    tiered_size: f64,
}

#[derive(Serialize, Debug, Default, PartialEq, Eq, Clone)]
struct TeamKafkaTopicsUsage {
    project_name: String,
    environment: String,
    team: String,
    service: String,
    status: String,
    service_name: String,
    tenant: String,
    cost: String,
    date: String,
    number_of_days: u8,
}

fn aggregate_topic_usage_by_team(
    topics: &[AivenApiKafkaTopic],
) -> Result<HashMap<TeamName, DataUsage>> {
    let mut usage_by_team: HashMap<String, DataUsage> = HashMap::new();

    for topic in topics {
        let Some(team_name) = topic.name.split('.').next() else {
            bail!("Unable to find team name in topic name: '{}'", topic.name)
        };

        let topic_usage = topic
            .partitions
            .iter()
            .map(|partition| (partition.size, partition.remote_size.unwrap_or(0.0)))
            .fold(
                DataUsage {
                    base_size: 0.0,
                    tiered_size: 0.0,
                },
                |acc, (base, tiered)| DataUsage {
                    base_size: acc.base_size + base,
                    tiered_size: acc.tiered_size + tiered,
                },
            );

        usage_by_team
            .entry(team_name.to_owned())
            .and_modify(|e: &mut DataUsage| {
                e.base_size += topic_usage.base_size;
                e.tiered_size += topic_usage.tiered_size;
            })
            .or_insert(topic_usage);
    }

    Ok(usage_by_team)
}

fn transform(
    kafka_base_cost_lines: &[AivenApiInvoiceLine],
    kafka_tiered_storage_cost_lines: &[AivenApiInvoiceLine],
) -> Result<Vec<TeamKafkaTopicsUsage>> {
    // We start by making collection of all tenants>envs>instances>teams, and their usage of Kafka
    let mut tenant_envs: HashMap<TenantEnv, Vec<KafkaInstance>> = HashMap::new();
    for line in kafka_base_cost_lines {
        // Get existing TenantEnv's HashMap of kafka instances if it exists
        let tags = line.tags.as_ref().expect("tags validated above");
        let tenant_key = TenantEnv {
            tenant: tags.tenant.clone(),
            environment: tags.environment.clone(),
            project_name: line.project_name.clone(),
        };

        let teams = aggregate_topic_usage_by_team(&line.kafka_instance.topics)?;
        let agg = teams.iter().fold(
            DataUsage {
                base_size: 0.0,
                tiered_size: 0.0,
            },
            |acc, (_, du)| DataUsage {
                base_size: acc.base_size + du.base_size,
                tiered_size: acc.tiered_size + du.tiered_size,
            },
        );
        info!(
            "Kafka instance '{}' has an aggregate topic usage: {agg:?}",
            &line.service_name
        );

        // Insert data into collector variable
        let service_name = line.service_name.clone();
        let kafka_instances = tenant_envs.entry(tenant_key).or_default();
        kafka_instances.push(KafkaInstance {
            service_name,
            aggregate_data_usage: agg,
            teams,
            invoice_state: line.invoice_state.to_string(),
            base_cost: line.line_total_local,
            year_month: line.timestamp_begin.format("%Y-%m").to_string(),
            days_in_month: line.timestamp_begin.num_days_in_month(),
        });
    }

    // With the collection we can calcuate each teams usage of Kafka by their topics combined byte size
    let mut bigquery_data_rows = Vec::new();
    for (tenant_env, kafka_instances) in &tenant_envs {
        info!(
            "Iterating over {tenant_env:?}'s {} kafka instance(s)",
            kafka_instances.len()
        );
        for instance in kafka_instances {
            let num_teams = instance.teams.len() as f64;

            info!(
                "Calculating kafka instance '{}'s cost w/status '{}' for {} team(s)",
                instance.service_name,
                instance.invoice_state,
                instance.teams.len(),
            );

            for (team_name, team_data_usage) in &instance.teams {
                let half_base_cost = instance.base_cost / 2.0;
                let team_divided_base_cost = half_base_cost / num_teams;

                let storage_weight =
                    team_data_usage.base_size / instance.aggregate_data_usage.base_size;
                let storage_weighted_storage_cost =
                    half_base_cost.mul_add(storage_weight, team_divided_base_cost);

                let cost = team_divided_base_cost + storage_weighted_storage_cost;

                bigquery_data_rows.push(TeamKafkaTopicsUsage {
                    project_name: tenant_env.project_name.clone(),
                    environment: tenant_env.environment.clone(),
                    team: team_name.clone(),
                    service: String::from("Kafka Shared"),
                    status: instance.invoice_state.to_string(),
                    service_name: instance.service_name.clone(),
                    tenant: tenant_env.tenant.clone(),
                    cost: cost.to_string(),
                    date: instance.year_month.clone(),
                    number_of_days: instance.days_in_month,
                });
            }

            // Not every Kafka instance has tiered storage, so we iterate separately
            // for the teams using it, calculate based on their tiered storage size
            let total_tiered_storage = instance.aggregate_data_usage.tiered_size;
            if total_tiered_storage == 0.0 {
                continue;
            }

            for tiered_storage_line in kafka_tiered_storage_cost_lines {
                if tiered_storage_line.service_name != instance.service_name
                    || tiered_storage_line.project_name != tenant_env.project_name
                {
                    continue;
                }

                let year_month = tiered_storage_line
                    .timestamp_begin
                    .format("%Y-%m")
                    .to_string();
                if instance.year_month != year_month {
                    continue;
                }

                for (name, usage) in &instance.teams {
                    if usage.tiered_size == 0.0 {
                        continue;
                    }

                    let cost = tiered_storage_line.line_total_local
                        * (usage.tiered_size / total_tiered_storage);

                    bigquery_data_rows.push(TeamKafkaTopicsUsage {
                        project_name: tenant_env.project_name.clone(),
                        environment: tenant_env.environment.clone(),
                        team: name.clone(),
                        service: String::from("Kafka Tiered Storage"),
                        status: instance.invoice_state.to_string(),
                        service_name: instance.service_name.clone(),
                        tenant: tenant_env.tenant.clone(),
                        cost: cost.to_string(),
                        date: year_month.clone(),
                        number_of_days: tiered_storage_line.timestamp_begin.num_days_in_month(),
                    });
                }
            }
        }
    }

    // At this point, the `team` string for each BigQueryTableRowData
    // should not contain, start with, or end with any of the below
    //     It should just be the team name
    let contains = [
        // Kafka streams join metadata
        "JOINTHIS",
        "JOINOTHER",
    ];
    let starts_with = [
        "__", // kafka connect meta topic, __connect_configs, __connect_offsets, __connect_status etc
    ];
    let ends_with = [
        // Kafka streams meta/internals
        "-repartition",
        "-changelog",
    ];
    // There are topic names this program did not correctly attribute to teams.
    let unwanted_topics: Vec<_> = bigquery_data_rows
        .iter()
        .filter(|r| {
            contains.contains(&r.team.as_str())
                || starts_with.iter().any(|c| r.team.starts_with(c))
                || ends_with.iter().any(|c| r.team.ends_with(c))
        })
        .cloned()
        .collect();

    // Here's where we keep the topics we want,
    // AKA the topics whose names should only contain team names
    let cleaned_teams: Vec<_> = bigquery_data_rows
        .into_iter()
        .filter(|t| !unwanted_topics.contains(t))
        .collect();
    info!("Found {} teams with topics", &cleaned_teams.len());
    if !unwanted_topics.is_empty() {
        info!("Topics we were not able to assign: {unwanted_topics:?}");
    }

    Ok(cleaned_teams)
}

async fn load(cfg: &Cfg, client: &Client, rows: Vec<TeamKafkaTopicsUsage>) -> Result<()> {
    let actual_rows: Vec<Row<TeamKafkaTopicsUsage>> = rows
        .into_iter()
        .map(|r| Row {
            insert_id: None,
            json: r,
        })
        .collect();

    // This is backwards for reasons, if we fail at getting the table _for any_ reason we just try to create it.
    if (client
        .table()
        .get(
            &cfg.bigquery_project_id,
            &cfg.bigquery_dataset,
            &cfg.bigquery_table,
        )
        .await)
        .is_err()
    {
        info!("table doesn't exist, creating: {}", cfg.bigquery_table);
        create_table(cfg, client.table()).await?;
    }

    info!("deleting rows with status not in 'paid'");
    let query_response = client
        .job()
        .query(
            &cfg.bigquery_project_id,
            &QueryRequest {
                query: format!(
                    "DELETE FROM `{}.{}.{}` WHERE status NOT IN ('paid')",
                    &cfg.bigquery_project_id, &cfg.bigquery_dataset, &cfg.bigquery_table
                ),
                ..Default::default()
            },
        )
        .await?;
    if let Some(rs) = query_response.total_rows {
        info!("Number of rows deleted: {}", rs);
    }

    info!(
        "inserting {} rows into table: {}",
        actual_rows.len(),
        cfg.bigquery_table
    );
    let response = client
        .tabledata()
        .insert(
            &cfg.bigquery_project_id,
            &cfg.bigquery_dataset,
            &cfg.bigquery_table,
            &InsertAllRequest {
                rows: actual_rows,
                ..Default::default()
            },
        )
        .await?;
    response
        .insert_errors
        .into_iter()
        .for_each(|e| info!("Error inserting row: {:?}", e));

    Ok(())
}

fn string_field(name: &str) -> TableFieldSchema {
    TableFieldSchema {
        name: name.to_owned(),
        data_type: TableFieldType::String,
        ..Default::default()
    }
}
async fn create_table(cfg: &Cfg, client: &BigqueryTableClient) -> Result<Table> {
    info!("creating table");
    let table = Table {
        table_reference: gcloud_bigquery::http::table::TableReference {
            project_id: cfg.bigquery_project_id.clone(),
            dataset_id: cfg.bigquery_dataset.clone(),
            table_id: cfg.bigquery_table.clone(),
        },
        schema: Some(TableSchema {
            fields: vec![
                string_field("project_name"),
                string_field("environment"),
                string_field("team"),
                string_field("service"),
                string_field("status"),
                string_field("service_name"),
                string_field("tenant"),
                string_field("cost"),
                string_field("date"),
                TableFieldSchema {
                    name: "number_of_days".to_owned(),
                    data_type: TableFieldType::Integer,
                    ..Default::default()
                },
            ],
        }),
        ..Default::default()
    };

    client
        .create(&table)
        .await
        .map_err(|e| anyhow!("Failed to create table: {}", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::aiven::AivenApiInvoiceLineTags;

    fn line(project: &str, service: &str, tags: Option<AivenApiInvoiceLineTags>) -> AivenApiInvoiceLine {
        AivenApiInvoiceLine {
            project_name: project.into(),
            service_name: service.into(),
            tags,
            ..Default::default()
        }
    }

    fn tagged(tenant: &str, environment: &str) -> Option<AivenApiInvoiceLineTags> {
        Some(AivenApiInvoiceLineTags {
            tenant: tenant.into(),
            environment: environment.into(),
        })
    }

    #[test]
    fn split_untagged_keeps_only_fully_tagged_lines() {
        let lines = vec![
            line("nav", "kafka-ok", tagged("nav", "prod")),
            line("dataplattform-prod", "my-kafka", None),
            line("nav", "kafka-half", tagged("nav", "")),
        ];

        let (tagged, untagged) = split_untagged(lines);

        let tagged_names: Vec<_> = tagged.iter().map(|k| k.service_name.as_str()).collect();
        let untagged_names: Vec<_> = untagged.iter().map(|k| k.service_name.as_str()).collect();
        assert_eq!(tagged_names, ["kafka-ok"]);
        assert_eq!(untagged_names, ["my-kafka", "kafka-half"]);
    }
}
