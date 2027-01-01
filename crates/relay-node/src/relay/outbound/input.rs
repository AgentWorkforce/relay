//! Parsing shared by process-authenticated and verified native sends.
use super::*;
use crate::relay::links::Endpoint;
use serde_json::{Map, Value};

pub(super) struct SendInput<'a> {
    pub channel: Option<String>,
    pub endpoint: Option<Endpoint>,
    pub text: &'a str,
}

impl<'a> SendInput<'a> {
    pub fn parse(request: &'a Map<String, Value>) -> Result<Self, OutboundError> {
        if request.contains_key("from") {
            return Err(OutboundError::new(
                400,
                "sender_not_allowed",
                "The sender is the calling session; do not name one.",
            ));
        }
        let recipient_error = || {
            OutboundError::new(
                400,
                "invalid_recipient",
                "Name exactly one destination: \"to\" (agent name), \"address\" (agent@machine), or \"channel\".",
            )
        };
        let by_address = request.contains_key("address");
        let by_name = request.contains_key("to");
        let by_channel = request.contains_key("channel");
        if usize::from(by_address) + usize::from(by_name) + usize::from(by_channel) != 1 {
            return Err(recipient_error());
        }
        let channel = if by_channel {
            let raw = request["channel"]
                .as_str()
                .map(str::trim)
                .map(|value| value.strip_prefix('#').unwrap_or(value))
                .filter(|value| {
                    !value.is_empty()
                        && !value.starts_with('#')
                        && value.chars().count() <= 200
                        && !value
                            .chars()
                            .any(|character| character.is_whitespace() || character.is_control())
                })
                .ok_or_else(recipient_error)?;
            Some(raw.to_string())
        } else {
            None
        };
        let endpoint = if by_channel {
            None
        } else {
            let raw = request[if by_address { "address" } else { "to" }]
                .as_str()
                .filter(|value| !value.is_empty())
                .ok_or_else(recipient_error)?;
            let endpoint = Endpoint::parse(raw).map_err(|error| {
                let code = if by_address {
                    "invalid_address"
                } else {
                    "invalid_recipient"
                };
                OutboundError::new(400, code, error.to_string())
            })?;
            if by_address && !endpoint.is_address() {
                return Err(OutboundError::new(
                    400,
                    "invalid_address",
                    "An address must be of the form \"agent@machine\".",
                ));
            }
            Some(endpoint)
        };
        let text = request
            .get("text")
            .and_then(Value::as_str)
            .filter(|text| !text.trim().is_empty())
            .ok_or_else(|| OutboundError::new(400, "invalid_text", "The message has no text."))?;
        Ok(Self {
            channel,
            endpoint,
            text,
        })
    }
}
