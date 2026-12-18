use std::{collections::HashMap, fmt::Display};

use chrono::{DateTime, Utc};
use color_eyre::eyre::{Result, bail};
use serde::Deserialize;
use serde::de::{self, Deserializer};
use tracing::info;

mod kafka_instance;
mod kafka_topic;
pub use self::kafka_instance::AivenApiKafka;
pub use self::kafka_topic::AivenApiKafkaTopic;
use crate::Cfg;

#[derive(Clone, Debug, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "lowercase")]
pub enum AivenInvoiceState {
    Paid,
    Mailed,
    Estimate,
}

impl Default for AivenInvoiceState {
    fn default() -> Self {
        Self::Mailed
    }
}

impl Display for AivenInvoiceState {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Paid => write!(f, "paid"),
            Self::Mailed => write!(f, "mailed"),
            Self::Estimate => write!(f, "estimate"),
        }
    }
}

#[derive(Debug, Deserialize)]
struct InvoicePeriod {
    begin_time: DateTime<Utc>,
}

#[derive(Debug, Deserialize)]
pub struct AivenInvoice {
    #[serde(rename(deserialize = "invoice_number"))]
    pub id: String,
    pub state: AivenInvoiceState,
    invoice_period: InvoicePeriod,
}

impl AivenInvoice {
    pub fn from_json_obj(input: &serde_json::Value) -> Result<Self> {
        let result = match serde_json::from_value(input.clone()) {
            Ok(line) => line,
            Err(e) => bail!(
                "Unable to parse json into expected data structure: {}: {:#?}",
                e,
                input
            ),
        };
        Ok(result)
    }

    pub fn from_json_list(list: &[serde_json::Value]) -> Result<Vec<Self>> {
        list.iter().map(Self::from_json_obj).collect()
    }

    pub async fn from_aiven_api(aiven_client: &reqwest::Client, cfg: &Cfg, starting_date: &str, ending_date: &str) -> Result<Vec<Self>> {
        let url = format!(
            "https://api.aiven.io/v1/organization/{}/invoices?starting_date={}&ending_date={}",
            cfg.org_id, starting_date, ending_date
        );
        let response = aiven_client
            .get(&url)
            .bearer_auth(&cfg.aiven_api_token)
            .send()
            .await?;
        let response_status = &response.status();
        let Ok(response_body) =
            serde_json::from_str::<HashMap<String, serde_json::Value>>(&response.text().await?)
        else {
            bail!("Unable to parse json returned from: GET {response_status} {url}")
        };
        let Some(response_invoices) = response_body
            .get("invoices")
            .and_then(|invoices| invoices.as_array())
        else {
            bail!("missing field name:\n\t`invoices`\n\t\tGET {response_status} {url}")
        };
        info!(
            "Collected {} invoice(s) from Aiven's API",
            &response_invoices.len()
        );
        Self::from_json_list(response_invoices)
    }
}
#[derive(Clone, Debug, Default, Deserialize, PartialEq, Eq)]
pub enum KafkaInvoiceLineCostType {
    #[default]
    Base,
    TieredStorage,
}

fn string_to_f64<'de, D>(deserializer: D) -> Result<f64, D::Error>
where
    D: Deserializer<'de>,
{
    let s = String::deserialize(deserializer)?;
    s.parse::<f64>().map_err(de::Error::custom)
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AivenApiInvoiceLineTags {
    #[serde(rename(deserialize = "billing:tenant"))]
    pub tenant: String,
    #[serde(rename(deserialize = "billing:environment"))]
    pub environment: String,
}

#[derive(Clone, Debug, Default, Deserialize)]
pub struct AivenApiInvoiceLine {
    #[serde(skip)]
    pub cost_type: KafkaInvoiceLineCostType,
    #[serde(rename(deserialize = "service_id"))]
    pub service_name: String,
    #[serde(rename(deserialize = "project_id"))]
    pub project_name: String,
    pub invoice_state: AivenInvoiceState,
    #[serde(skip)]
    pub kafka_instance: AivenApiKafka,
    #[serde(rename(deserialize = "total"), deserialize_with = "string_to_f64")]
    pub line_total_local: f64,
    #[serde(rename(deserialize = "begin_time"))]
    pub timestamp_begin: DateTime<Utc>,
    pub tags: Option<AivenApiInvoiceLineTags>,
}

impl AivenApiInvoiceLine {
    pub fn from_json_obj(obj: &serde_json::Value) -> Result<Self> {
        let mut result: Self = match serde_json::from_value(obj.clone()) {
            Ok(line) => line,
            Err(e) => bail!(
                "Unable to parse json into expected data structure: {}: {:#?}",
                e,
                obj
            ),
        };
        let key = "description";
        let Some(description) = obj.get(key).and_then(serde_json::Value::as_str) else {
            bail!("missing field name:\n\t`{key}`\n\t\t{obj:#?}")
        };
        result.cost_type = KafkaInvoiceLineCostType::Base;
        if description
            .to_lowercase()
            .contains(": kafka tiered storage")
        {
            result.cost_type = KafkaInvoiceLineCostType::TieredStorage;
        }
        Ok(result)
    }

    pub fn from_json_list(list: &[&mut serde_json::Value]) -> Result<Vec<Self>> {
        list.iter().map(|obj| Self::from_json_obj(obj)).collect()
    }

    pub async fn populate_with_topics_from_aiven_api(
        mut self,
        reqwest_client: &reqwest::Client,
        cfg: &Cfg,
    ) -> Result<Self> {
        self.kafka_instance = AivenApiKafka::populate_from_aiven_api(
            reqwest_client,
            cfg,
            &self.project_name,
            &self.service_name,
        )
        .await?;
        let (tenant, environment) = self
            .tags
            .as_ref()
            .map(|t| (t.tenant.as_str(), t.environment.as_str()))
            .unwrap_or(("<missing>", "<missing>"));
        info!(
            "Found {} topics for {}'s '{}' environment kafka instance '{}'",
            self.kafka_instance.topics.len(),
            tenant,
            environment,
            self.service_name
        );
        Ok(self)
    }

    pub async fn from_aiven_api(
        reqwest_client: &reqwest::Client,
        cfg: &Cfg,
        invoice_id: &str,
        invoice_state: &AivenInvoiceState,
    ) -> Result<Vec<Self>> {
        let url = format!(
            "https://api.aiven.io/v1/organization/{}/invoices/{}/lines",
            cfg.org_id, invoice_id,
        );
        let response = reqwest_client
            .get(&url)
            .bearer_auth(&cfg.aiven_api_token)
            .send()
            .await?;
        let response_status = &response.status();
        let Ok(response_body) =
            serde_json::from_str::<HashMap<String, serde_json::Value>>(&(response.text().await?))
        else {
            bail!("Unable to parse json returned from: GET {response_status} {url}")
        };
        let Some(response_invoice_lines) = response_body
            .get("lines")
            .and_then(|invoices| invoices.as_array())
        else {
            bail!("missing field name:\n\t`lines`\n\t\tGET {response_status} {url}")
        };

        // Keep only Kafka related invoices
        let mut copy = response_invoice_lines.clone();
        let kafka_invoice_lines: Vec<_> = copy
            .iter_mut()
            .filter(|line| {
                line.get("service_type").and_then(serde_json::Value::as_str) == Some("kafka")
            })
            .map(|json| {
                if let Some(map) = json.as_object_mut() {
                    map.insert(
                        "invoice_id".to_string(),
                        serde_json::to_value(invoice_id.to_string())?,
                    );
                    map.insert(
                        "invoice_state".to_string(),
                        serde_json::to_value(invoice_state.to_string())?,
                    );
                }

                Ok(json)
            })
            .collect::<Result<Vec<_>>>()?;

        info!(
            "invoice id '{invoice_id}' had {} line(s), of which {:?} were Kafka related",
            &response_invoice_lines.len(),
            &kafka_invoice_lines.len()
        );

        Self::from_json_list(&kafka_invoice_lines)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn invoice_line_json(tags: serde_json::Value) -> serde_json::Value {
        serde_json::json!({
            "service_id": "my-kafka",
            "project_id": "dataplattform-prod",
            "invoice_state": "estimate",
            "total": "105.08",
            "begin_time": "2026-12-01T00:00:00Z",
            "tags": tags,
            "description": "my-kafka: Kafka Startup-4 google-europe-west1",
        })
    }

    #[test]
    fn invoice_line_accepts_null_tags() {
        let parsed = AivenApiInvoiceLine::from_json_obj(&invoice_line_json(serde_json::Value::Null))
            .expect("line with null tags should parse");
        assert!(parsed.tags.is_none());
    }

    #[test]
    fn invoice_line_accepts_missing_tags() {
        let mut line = invoice_line_json(serde_json::Value::Null);
        line.as_object_mut().unwrap().remove("tags");
        let parsed = AivenApiInvoiceLine::from_json_obj(&line).expect("line without tags should parse");
        assert!(parsed.tags.is_none());
    }

    #[test]
    fn invoice_line_parses_billing_tags() {
        let line = invoice_line_json(serde_json::json!({
            "billing:tenant": "dataplattform",
            "billing:environment": "prod",
        }));
        let parsed = AivenApiInvoiceLine::from_json_obj(&line).expect("line with tags should parse");
        let tags = parsed.tags.expect("tags should be present");
        assert_eq!(tags.tenant, "dataplattform");
        assert_eq!(tags.environment, "prod");
    }
}
