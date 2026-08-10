use chrono::{DateTime, Duration, Utc};
use nostr::PublicKey;

use crate::client::{create_response_with_id_if_accepted, extract_d_tag, BuzzClient};
use crate::error::CliError;
use crate::validate::{parse_uuid, read_or_stdin, sdk_err};

const SCHEDULE_MARKER: &str = "buzz:scheduled-message:v1";

fn parse_delay(raw: &str) -> Result<Duration, CliError> {
    let raw = raw.trim();
    if raw.len() < 2 {
        return Err(CliError::Usage(
            "--after must be a positive duration such as 2m, 1h, or 1d".into(),
        ));
    }
    let (number, suffix) = raw.split_at(raw.len() - 1);
    let amount: i64 = number.parse().map_err(|_| {
        CliError::Usage("--after must be a positive duration such as 2m, 1h, or 1d".into())
    })?;
    if amount <= 0 {
        return Err(CliError::Usage("--after must be greater than zero".into()));
    }
    match suffix {
        "s" => Ok(Duration::seconds(amount)),
        "m" => Ok(Duration::minutes(amount)),
        "h" => Ok(Duration::hours(amount)),
        "d" => Ok(Duration::days(amount)),
        _ => Err(CliError::Usage("--after must end in s, m, h, or d".into())),
    }
}

fn resolve_scheduled_for(
    at: Option<&str>,
    after: Option<&str>,
    now: DateTime<Utc>,
) -> Result<DateTime<Utc>, CliError> {
    let scheduled_for = match (at, after) {
        (Some(raw), None) => DateTime::parse_from_rfc3339(raw)
            .map_err(|e| CliError::Usage(format!("--at must be RFC 3339: {e}")))?
            .with_timezone(&Utc),
        (None, Some(raw)) => now
            .checked_add_signed(parse_delay(raw)?)
            .ok_or_else(|| CliError::Usage("scheduled time is out of range".into()))?,
        _ => {
            return Err(CliError::Usage(
                "provide exactly one of --at or --after".into(),
            ));
        }
    };
    if scheduled_for <= now {
        return Err(CliError::Usage(
            "scheduled time must be in the future".into(),
        ));
    }
    Ok(scheduled_for)
}

fn normalize_mentions(values: &[String]) -> Result<Vec<String>, CliError> {
    let mut mentions = Vec::new();
    for value in values {
        let pubkey = PublicKey::parse(value)
            .map_err(|_| CliError::Usage(format!("invalid --mention pubkey: {value}")))?
            .to_hex();
        if !mentions.contains(&pubkey) {
            mentions.push(pubkey);
        }
    }
    if mentions.len() > 50 {
        return Err(CliError::Usage("too many --mention values (max 50)".into()));
    }
    Ok(mentions)
}

fn scheduled_message_definition(
    scheduled_for: DateTime<Utc>,
    content: &str,
    mentions: &[String],
) -> serde_json::Value {
    serde_json::json!({
        "name": format!("Scheduled message — {}", scheduled_for.to_rfc3339()),
        "description": SCHEDULE_MARKER,
        "trigger": {
            "on": "schedule",
            "at": scheduled_for.to_rfc3339(),
        },
        "steps": [{
            "id": "send",
            "action": "send_message",
            "text": content,
            "mentions": mentions,
        }],
        "enabled": true,
    })
}

fn is_scheduled_message(definition: &serde_json::Value) -> bool {
    definition
        .get("description")
        .and_then(serde_json::Value::as_str)
        == Some(SCHEDULE_MARKER)
        && definition
            .pointer("/trigger/on")
            .and_then(serde_json::Value::as_str)
            == Some("schedule")
        && definition.pointer("/trigger/at").is_some()
}

pub async fn cmd_create(
    client: &BuzzClient,
    channel: &str,
    at: Option<&str>,
    after: Option<&str>,
    content: &str,
    mentions: &[String],
) -> Result<(), CliError> {
    let channel_uuid = parse_uuid(channel)?;
    let content = read_or_stdin(content)?;
    if content.trim().is_empty() {
        return Err(CliError::Usage(
            "scheduled message content cannot be empty".into(),
        ));
    }
    let scheduled_for = resolve_scheduled_for(at, after, Utc::now())?;
    let mentions = normalize_mentions(mentions)?;
    let definition = scheduled_message_definition(scheduled_for, &content, &mentions).to_string();
    let schedule_id = uuid::Uuid::new_v4();
    let builder =
        buzz_sdk::build_workflow_def(channel_uuid, schedule_id, &definition).map_err(sdk_err)?;
    let event = client.sign_event(builder)?;
    let response = client.submit_event(event).await?;
    let enriched =
        create_response_with_id_if_accepted(&response, "schedule_id", &schedule_id.to_string());
    let mut value: serde_json::Value = serde_json::from_str(&enriched).unwrap_or_default();
    if value.get("accepted").and_then(serde_json::Value::as_bool) == Some(true) {
        value["scheduled_for"] = serde_json::json!(scheduled_for.to_rfc3339());
    }
    println!("{value}");
    Ok(())
}

pub async fn cmd_list(client: &BuzzClient, channel: &str) -> Result<(), CliError> {
    let channel = parse_uuid(channel)?.to_string();
    let author = client.keys().public_key().to_hex();
    let filter = serde_json::json!({
        "kinds": [30620],
        "authors": [author],
        "#h": [channel],
        "limit": 200,
    });
    let response = client.query(&filter).await?;
    let events: Vec<serde_json::Value> = serde_json::from_str(&response).unwrap_or_default();
    let mut schedules: Vec<serde_json::Value> = events
        .iter()
        .filter_map(|event| {
            let definition: serde_json::Value =
                serde_json::from_str(event.get("content")?.as_str()?).ok()?;
            if !is_scheduled_message(&definition) {
                return None;
            }
            Some(serde_json::json!({
                "schedule_id": extract_d_tag(event),
                "scheduled_for": definition.pointer("/trigger/at"),
                "content": definition.pointer("/steps/0/text"),
                "mentions": definition.pointer("/steps/0/mentions").cloned().unwrap_or_else(|| serde_json::json!([])),
                "enabled": definition.get("enabled").and_then(serde_json::Value::as_bool).unwrap_or(true),
            }))
        })
        .collect();
    schedules.sort_by(|left, right| {
        left.get("scheduled_for")
            .and_then(serde_json::Value::as_str)
            .cmp(
                &right
                    .get("scheduled_for")
                    .and_then(serde_json::Value::as_str),
            )
    });
    println!("{}", serde_json::Value::Array(schedules));
    Ok(())
}

pub async fn cmd_cancel(client: &BuzzClient, schedule: &str) -> Result<(), CliError> {
    let schedule = parse_uuid(schedule)?.to_string();
    let author = client.keys().public_key().to_hex();
    let filter = serde_json::json!({
        "kinds": [30620],
        "authors": [author],
        "#d": [schedule],
        "limit": 1,
    });
    let response = client.query(&filter).await?;
    let events: Vec<serde_json::Value> = serde_json::from_str(&response).unwrap_or_default();
    let is_schedule = events
        .first()
        .and_then(|event| event.get("content"))
        .and_then(serde_json::Value::as_str)
        .and_then(|content| serde_json::from_str::<serde_json::Value>(content).ok())
        .is_some_and(|definition| is_scheduled_message(&definition));
    if !is_schedule {
        return Err(CliError::NotFound(format!(
            "scheduled message not found: {schedule}"
        )));
    }
    crate::commands::workflows::cmd_delete_workflow(client, &schedule).await
}

pub async fn dispatch(cmd: crate::SchedulesCmd, client: &BuzzClient) -> Result<(), CliError> {
    use crate::SchedulesCmd;
    match cmd {
        SchedulesCmd::Create {
            channel,
            at,
            after,
            content,
            mentions,
        } => {
            cmd_create(
                client,
                &channel,
                at.as_deref(),
                after.as_deref(),
                &content,
                &mentions,
            )
            .await
        }
        SchedulesCmd::List { channel } => cmd_list(client, &channel).await,
        SchedulesCmd::Cancel { schedule } => cmd_cancel(client, &schedule).await,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn after_duration_resolves_from_now() {
        let now = DateTime::parse_from_rfc3339("2026-08-10T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert_eq!(
            resolve_scheduled_for(None, Some("2m"), now).unwrap(),
            now + Duration::minutes(2)
        );
    }

    #[test]
    fn absolute_time_must_be_future() {
        let now = DateTime::parse_from_rfc3339("2026-08-10T18:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        assert!(resolve_scheduled_for(Some("2026-08-10T17:59:59Z"), None, now).is_err());
    }

    #[test]
    fn generated_definition_is_identifiable() {
        let at = DateTime::parse_from_rfc3339("2026-08-10T19:00:00Z")
            .unwrap()
            .with_timezone(&Utc);
        let definition = scheduled_message_definition(at, "@JG HEY!", &["a".repeat(64)]);
        assert!(is_scheduled_message(&definition));
        assert_eq!(
            definition
                .pointer("/steps/0/text")
                .and_then(serde_json::Value::as_str),
            Some("@JG HEY!")
        );
    }
}
