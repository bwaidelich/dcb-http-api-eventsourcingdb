//! EventSourcingDB, in the terms of the DCB HTTP API.
//!
//! EventSourcingDB writes one request after the other and numbers the events
//! without gaps, so events become visible in the order of their positions. It
//! checks an append condition, which is an EventQL query, and writes the events
//! in one step. Its ids count from 0, so a position is the id plus one.

use std::time::Duration;

use chrono::{DateTime, SecondsFormat, Utc};
use dcb_http_gateway::{
    AppendCondition, Capabilities, Event, EventStore, Page, Position, Query, Selection, SequencedEvent, StoreError,
    Subscription, bounded,
};
use eventsourcingdb::client::request_options::{Bound, BoundType, ObserveEventsOptions};
use eventsourcingdb::client::{Client, Precondition};
use eventsourcingdb::error::{ClientError, code};
use eventsourcingdb::event::EventCandidate;
use futures_util::{StreamExt, TryStreamExt};
use reqwest::header::SERVER;
use serde::Deserialize;
use serde_json::Value;
use url::Url;

use crate::mapping;

/// Who wrote the events, which EventSourcingDB wants to know.
const SOURCE: &str = "urn:dcb-http-api";

/// A page of large events ends early, so that it fits into memory.
const PAGE_BYTES: usize = 16 * 1024 * 1024;

pub struct Connection {
    pub url: Url,
    pub token: String,
    pub subject: String,
    /// With the dot at its end.
    pub type_prefix: String,
    pub timeout: Duration,
}

pub struct EventSourcingDb {
    client: Client,
    subject: String,
    type_prefix: String,
    timeout: Duration,
}

/// An event as EventQL returns it.
#[derive(Deserialize)]
struct Row {
    id: String,
    r#type: String,
    time: DateTime<Utc>,
    data: Value,
}

impl EventSourcingDb {
    pub async fn connect(connection: Connection) -> Result<Self, StoreError> {
        let Connection { url, token, subject, type_prefix, timeout } = connection;
        let store = Self { client: Client::new(url, token), subject, type_prefix, timeout };
        bounded(timeout, async { store.client.verify_api_token().await.map_err(store_error) }).await?;
        Ok(store)
    }

    /// The events this gateway is for, as conditions on `e`.
    fn conditions(&self, query: Option<&Query>) -> Vec<String> {
        let mut conditions = vec![
            format!("e.subject == {}", mapping::literal(&self.subject)),
            format!("STARTSWITH(e.type, {})", mapping::literal(&self.type_prefix)),
        ];
        conditions.extend(query.map(|query| mapping::conditions(query, &self.type_prefix)).unwrap_or_default());
        conditions
    }

    async fn select(&self, selection: Selection) -> Result<Page, StoreError> {
        let Selection { query, after, backwards, limit } = selection;
        let mut conditions = self.conditions(query.as_ref());
        if let Some(after) = after {
            let next = id_after(after)?;
            conditions.push(match backwards {
                true => format!("e.id AS INT < {}", next - 1),
                false => format!("e.id AS INT >= {next}"),
            });
        }
        // Without the cast, 10 would come before 9.
        let query = format!(
            "FROM e IN events WHERE {} ORDER BY e.id AS INT {} TOP {} PROJECT INTO e",
            conditions.join(" AND "),
            if backwards { "DESC" } else { "ASC" },
            u64::from(limit) + 1
        );
        let mut rows = self.client.run_eventql_query(&query).await.map_err(store_error)?;
        let mut page = Page::default();
        let mut bytes = 0;
        while let Some(row) = rows.try_next().await.map_err(store_error)? {
            if page.events.len() == limit as usize || bytes >= PAGE_BYTES {
                page.more = true;
                break;
            }
            let row = Row::deserialize(row).map_err(|error| unexpected(error.to_string()))?;
            let event = self.sequenced(&row.id, &row.r#type, &row.time, &row.data)?;
            bytes += size(&event.event);
            page.events.push(event);
        }
        Ok(page)
    }

    async fn write(&self, events: Vec<Event>, condition: Option<AppendCondition>) -> Result<Position, StoreError> {
        let ids: Option<Vec<String>> = events.iter().map(|event| event.id.clone()).collect();
        let events: Vec<EventCandidate> = events
            .into_iter()
            .map(|event| {
                EventCandidate::builder()
                    .source(SOURCE)
                    .subject(self.subject.as_str())
                    .ty(format!("{}{}", self.type_prefix, mapping::escape_type(&event.event_type)))
                    .data(mapping::to_stored(event))
                    .build()
            })
            .collect();
        let mut preconditions = Vec::new();
        if let Some(AppendCondition { fail_if_events_match, after }) = &condition {
            let mut conditions = self.conditions(Some(fail_if_events_match));
            if let Some(after) = after {
                conditions.push(format!("e.id AS INT >= {}", id_after(*after)?));
            }
            preconditions.push(Precondition::is_eventql_query_true(format!(
                "FROM e IN events WHERE {} PROJECT INTO COUNT() == 0",
                conditions.join(" AND ")
            )));
        }
        let failed = match self.client.write_events(events, preconditions).await {
            Ok(written) => {
                let last = written.last().ok_or_else(|| unexpected("no event was written".into()))?;
                return position(last.id());
            }
            Err(error) => store_error(error),
        };
        match (failed, condition, ids) {
            (StoreError::ConditionFailed, Some(condition), Some(ids)) => self.repeated(condition, ids).await,
            (failed, ..) => Err(failed),
        }
    }

    /// Whether the condition failed only because the same append succeeded
    /// before, and its answer may have been lost. Events never change, so this
    /// need not happen in one step with the append.
    async fn repeated(&self, condition: AppendCondition, ids: Vec<String>) -> Result<Position, StoreError> {
        let AppendCondition { fail_if_events_match, after } = condition;
        let limit = u32::try_from(ids.len()).map_err(|_| StoreError::ConditionFailed)?;
        let selection = Selection { query: Some(fail_if_events_match), after, backwards: false, limit };
        let found = self.select(selection).await?.events;
        let same =
            found.len() == ids.len() && found.iter().zip(&ids).all(|(found, id)| found.event.id.as_ref() == Some(id));
        found.last().filter(|_| same).map(|last| last.position).ok_or(StoreError::ConditionFailed)
    }

    fn sequenced(
        &self,
        id: &str,
        event_type: &str,
        time: &DateTime<Utc>,
        data: &Value,
    ) -> Result<SequencedEvent, StoreError> {
        let event_type = event_type.strip_prefix(&self.type_prefix).unwrap_or(event_type);
        Ok(SequencedEvent {
            position: position(id)?,
            recorded_at: Some(time.to_rfc3339_opts(SecondsFormat::AutoSi, true)),
            event: mapping::from_stored(mapping::unescape_type(event_type), data)
                .map_err(|error| unexpected(format!("event {id}: {error}")))?,
        })
    }
}

impl EventStore for EventSourcingDb {
    const NAME: &'static str = "EventSourcingDB";
    const CAPABILITIES: Capabilities = Capabilities {
        idempotent_append: true,
        read_backwards: true,
        subscribe: true,
        event_id: true,
        metadata: true,
        content_type: true,
        binary_data: true,
    };

    /// The client does not tell the version, but every answer names it, such
    /// as "EventSourcingDB/1.3.0".
    async fn version(&self) -> Option<String> {
        let url = self.client.get_base_url().join("api/v2/system/ping").ok()?;
        let answer = tokio::time::timeout(self.timeout, reqwest::get(url)).await.ok()?.ok()?;
        let server = answer.headers().get(SERVER)?.to_str().ok()?;
        server.strip_prefix("EventSourcingDB/").map(Into::into)
    }

    async fn head(&self) -> Result<Option<Position>, StoreError> {
        let last = Selection { query: None, after: None, backwards: true, limit: 1 };
        let page = bounded(self.timeout, self.select(last)).await?;
        Ok(page.events.last().map(|event| event.position))
    }

    async fn read(&self, selection: Selection) -> Result<Page, StoreError> {
        bounded(self.timeout, self.select(selection)).await
    }

    async fn append(&self, events: Vec<Event>, condition: Option<AppendCondition>) -> Result<Position, StoreError> {
        bounded(self.timeout, self.write(events, condition)).await
    }

    /// EventSourcingDB sends every event of the subject, the query is applied
    /// here. It also sends a sign of life, without which the client gives up.
    async fn subscribe(&self, query: Option<Query>, after: Option<Position>) -> Result<Subscription, StoreError> {
        let next = after.map(id_after).transpose()?.map(|id| id.to_string());
        let options = ObserveEventsOptions {
            lower_bound: next.as_deref().map(|id| Bound { bound_type: BoundType::Inclusive, id }),
            recursive: false,
            from_latest_event: None,
        };
        let observe = async { self.client.observe_events(&self.subject, Some(options)).await.map_err(store_error) };
        let events = bounded(self.timeout, observe).await?;
        let store = Self {
            client: Client::new(self.client.get_base_url().clone(), self.client.get_api_token()),
            subject: self.subject.clone(),
            type_prefix: self.type_prefix.clone(),
            timeout: self.timeout,
        };
        let events = events.map_err(store_error).try_filter_map(move |event| {
            let ours = event.ty().starts_with(&store.type_prefix);
            let event = ours.then(|| store.sequenced(event.id(), event.ty(), event.time(), event.data())).transpose();
            let event = event.map(|event| {
                event.filter(|event| query.as_ref().is_none_or(|query| mapping::matches(query, &event.event)))
            });
            async move { event }
        });
        Ok(events.boxed())
    }
}

fn store_error(error: ClientError) -> StoreError {
    let ClientError::DbApiError(reported) = &error else {
        return StoreError::Unavailable(with_causes(&error));
    };
    let description = reported.description.clone();
    match reported.code.as_str() {
        code::PRECONDITION_VIOLATED => StoreError::ConditionFailed,
        code::EVENT_TOO_LARGE | code::QUERY_TOO_LONG | code::QUERY_TOO_DEEP => StoreError::TooLarge(description),
        code::EVENT_SCHEMA_VIOLATED | code::EVENT_SCHEMA_UNREGISTERED => StoreError::Invalid(description),
        _ if reported.status == reqwest::StatusCode::PAYLOAD_TOO_LARGE => {
            StoreError::TooLarge("the request is too large for EventSourcingDB".into())
        }
        _ => StoreError::Unavailable(error.to_string()),
    }
}

/// The errors of the HTTP client say what happened only in their causes.
fn with_causes(error: &dyn std::error::Error) -> String {
    let mut text = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        text += &format!(": {error}");
        cause = error.source();
    }
    text
}

fn unexpected(what: String) -> StoreError {
    StoreError::Unavailable(format!("unexpected answer of EventSourcingDB: {what}"))
}

fn position(id: &str) -> Result<Position, StoreError> {
    let id: u64 = id.parse().map_err(|_| unexpected(format!("the event id {id:?}")))?;
    Ok(Position(id + 1))
}

/// The id that follows the position, which is the same number.
fn id_after(position: Position) -> Result<i64, StoreError> {
    i64::try_from(position.0).map_err(|_| StoreError::Invalid(format!("\"{}\" is not a position", position.0)))
}

fn size(event: &Event) -> usize {
    let metadata: usize = event.metadata.iter().map(|(key, value)| key.len() + value.len()).sum();
    event.event_type.len() + event.data.len() + event.tags.iter().map(String::len).sum::<usize>() + metadata
}
