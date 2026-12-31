use std::thread::sleep;
use std::time::Duration;

use anyhow::{Context, Result, bail};
use itertools::Itertools;
use jiff::Timestamp;
use retry::{
  delay::{Exponential, jitter},
  retry,
};
use serde::{Serialize, de::DeserializeOwned};
use serde_json::Value;
use ureq::{
  Body,
  http::{Response, StatusCode},
};

use crate::rate_limit::RateLimit;
use crate::{appcontext::AppContext, config::BASE_URL};
use crate::{commands::oauthset::refresh_token, utils::ExpectedError};

pub mod scalars {
  #![allow(non_camel_case_types)]

  use jiff::Timestamp;

  pub type date = String;
  pub type citext = String;
  pub type jsonb = serde_json::Value;
  pub type json = serde_json::Value;
  pub type numeric = f64;
  pub type float8 = f64;
  pub type bigint = i64;
  pub type smallint = i16;
  pub type timestamp = String;
  pub type timestamptz = Timestamp;
}

pub fn handle_response(context: &mut AppContext, res: Response<Body>) -> Result<Value> {
  let code = res.status();

  if code == StatusCode::TOO_MANY_REQUESTS
    && let Some(retry_after) = res.headers().get("Retry-After")
  {
    let retry_after = retry_after
      .to_str()
      .context("Failed to get <i>Retry-After</i> header value")?
      .parse::<u64>()
      .context("Failed to parse <i>Retry-After</i> header")?;
    let duration = Duration::from_secs(retry_after);
    log::info!("Encountered Retry-After header sleeping for {}", duration.as_secs());
    sleep(duration);
    bail!("Rate limited, retrying");
  }

  let (daily, rate_limit): (Vec<_>, Vec<_>) = RateLimit::from_headers(res.headers())
    .context("Failed to parse rate limit")?
    .into_iter()
    .partition(|limit| limit.name().eq_ignore_ascii_case("daily"));

  if let Some(daily) = daily.first()
    && daily.remaining() == 0
  {
    return Err(ExpectedError::DailyRateLimit.into());
  }

  if let Some(rate_limit) = rate_limit.first() {
    context.rate_limit = rate_limit.remaining().max(1) as usize;

    if rate_limit.remaining() == 0 {
      let duration = rate_limit.reset().unwrap_or(Duration::from_secs(1));
      log::info!("Reached rate limit sleeping for {}", duration.as_secs());
      sleep(duration);
    }
  }

  let body = res.into_body().read_to_string()?;

  let json = serde_json::from_str::<Value>(&body).with_context(|| format!("Failed to parse JSON<br>>{body}"))?;

  let mut logged = json.clone();
  redact(&mut logged);
  log::debug!("{logged}");

  let mut errors = Vec::<String>::new();
  collect_errors(&json, &mut errors);

  if errors.is_empty() && !code.is_success() {
    errors.push(body);
  }

  if !errors.is_empty() {
    let msg = format!("Request failed <i>{code}</i><br>{}", errors.join("<br>>"));
    log::error!("{msg}");

    bail!(msg);
  }

  Ok(json)
}

fn redact(value: &mut Value) {
  const SENSITIVE_KEYS: &[&str] = &["access_token", "refresh_token", "id_token"];

  if let Value::Object(map) = value {
    for key in SENSITIVE_KEYS {
      if let Some(val) = map.get_mut(*key) {
        *val = Value::String("[redacted]".into());
      }
    }
  }
}

fn collect_errors(value: &serde_json::Value, errors: &mut Vec<String>) {
  match value {
    Value::Array(arr) => {
      for val in arr {
        collect_errors(val, errors);
      }
    }
    Value::Object(map) => {
      if let Some(val) = map.get("error").or(map.get("errors")) {
        if let Some(e) = val.as_str() {
          errors.push(
            map
              .get("error_description")
              .or(map.get("message"))
              .and_then(Value::as_str)
              .map_or_else(|| e.to_string(), |desc| format!("{e} — {desc}")),
          );
        } else if let Some(vec) = val.as_array() {
          errors.extend(vec.iter().filter_map(Value::as_str).map(ToString::to_string));
        }
      }

      for val in map.values() {
        collect_errors(val, errors);
      }
    }
    _ => {}
  }
}

pub fn send_request<T: Serialize, R: DeserializeOwned>(
  context: &mut AppContext,
  operation_name: &str,
  request_body: T,
) -> Result<R> {
  if context.config.access_token.is_empty() {
    return Err(ExpectedError::Unauthorized.into());
  }

  if let Some(token_expires_at) = context.config.token_expires_at
    && Timestamp::now().duration_until(token_expires_at).is_negative()
    && !context.config.refresh_token.is_empty()
  {
    refresh_token(context)?;
  }

  let json = retry(Exponential::from_millis(10).map(jitter).take(3), || {
    let res = context
      .agent
      .post(format!("{}{}", BASE_URL, "/v1/graphql"))
      .header("authorization", format!("Bearer {}", context.config.access_token))
      .send_json(&request_body)
      .context("Failed to send request")?;

    if res.status() == StatusCode::UNAUTHORIZED {
      return Err(ExpectedError::Unauthorized.into());
    }

    handle_response(context, res)
  })
  .map_err(|err| err.error)
  .context(format!("<i>{operation_name}</i> request failed"))?;

  serde_json::from_value(json).context(format!("Failed to deserialize <i>{operation_name}</i> response"))
}

pub fn batch_requests<T: Serialize, R: DeserializeOwned>(
  context: &mut AppContext,
  operation_name: &str,
  request_bodies: &[T],
) -> Result<Vec<R>> {
  request_bodies
    .iter()
    .batching(|it| {
      let chunk = it.take(context.rate_limit).collect::<Vec<_>>();
      if chunk.is_empty() {
        None
      } else {
        log::debug!("Batching {}", chunk.len());
        Some(send_request::<_, Vec<R>>(context, operation_name, chunk))
      }
    })
    .flatten_ok()
    .collect()
}
