//! Inbound webhooks, test messages, and queue depth inspection.

use super::*;

impl Core {
    /// Gives the agent an inbound webhook: a channel only it listens to and
    /// a webhook bound to that channel. Whatever is POSTed to the URL with
    /// the bearer becomes a message in the session. An agent that already
    /// has one gets it back without its secret.
    pub async fn create_webhook(&self, name: &str) -> Result<WebhookResult, RpcError> {
        let registration = self.registration_named(name)?;
        let lock = self.target_locks.get(&registration.target.key());
        let _changing = lock.lock().await;
        let registration = self.registration_named(name)?;
        if let Some(hook) = &registration.webhook {
            return Ok(WebhookResult {
                id: hook.id.clone(),
                url: hook.url.clone(),
                secret: None,
                created: false,
            });
        }
        let key = self.key_for(&registration).ok_or_else(|| key_gone(name))?;
        let token = self
            .store
            .read(|s| s.tokens.get(name).cloned())
            .ok_or_else(|| not_registered(name))?;
        let base = &registration.base_url;
        let channel = Webhook::channel_name(name, Some(&random_hex(16)));
        let failed = |error: &relaycast::RelayError| {
            relaycast_error(error, format!("Could not create a webhook for @{name}."))
        };
        let channel_id = match client::ensure_channel(
            base,
            &token,
            &channel,
            &format!("Inbound webhook for @{name}"),
        )
        .await
        {
            Ok(channel_id) => channel_id,
            // The channel may exist even though reading it back failed.
            Err(error) => {
                self.delete_channel_or_retry(base, &key, &channel).await;
                return Err(failed(&error));
            }
        };
        let hook =
            match client::create_webhook(base, &key, &format!("@{name} webhook"), &channel).await {
                Ok(hook) => hook,
                Err(error) => {
                    self.delete_channel_or_retry(base, &key, &channel).await;
                    return Err(failed(&error));
                }
            };
        let mut updated = registration.clone();
        updated.webhook = Some(Webhook {
            id: hook.id.clone(),
            url: hook.url.clone(),
            token: hook.token.clone(),
            channel_name: channel.clone(),
            channel_id,
        });
        // Saved means the merged store still holds it: another process may
        // have removed the agent meanwhile, and its removal wins.
        let saved = self
            .store
            .update(|store| store.update(updated))
            .map_err(|error| {
                RpcError::new(
                    ErrorKind::StoreFailed,
                    format!("Could not save the webhook, so it was removed again. {error}"),
                )
            })
            .and_then(|_| {
                let kept = self.store.read(|s| {
                    s.registration_named(name)
                        .and_then(|r| r.webhook.as_ref())
                        .is_some_and(|w| w.id == hook.id)
                });
                kept.then_some(()).ok_or_else(|| {
                    RpcError::new(
                        ErrorKind::NotFound,
                        format!("@{name} was removed meanwhile, so its webhook was removed too."),
                    )
                })
            });
        if let Err(error) = saved {
            let _ = client::delete_webhook(base, &key, &hook.id).await;
            self.delete_channel_or_retry(base, &key, &channel).await;
            return Err(error);
        }
        self.hub.invalidated(Listing::Agents);
        Ok(WebhookResult {
            id: hook.id,
            url: hook.url,
            secret: Some(hook.token),
            created: true,
        })
    }

    /// Stops the agent's webhook: its URL and bearer no longer work. True
    /// when there was none.
    pub async fn revoke_webhook(&self, name: &str) -> Result<bool, RpcError> {
        let registration = self.registration_named(name)?;
        let lock = self.target_locks.get(&registration.target.key());
        let Ok(_changing) = lock.try_lock() else {
            return Err(busy());
        };
        let registration = self.registration_named(name)?;
        let Some(webhook) = registration.webhook.clone() else {
            return Ok(true);
        };
        let key = self.key_for(&registration).ok_or_else(|| key_gone(name))?;
        let base = &registration.base_url;
        let removed = async {
            client::delete_webhook(base, &key, &webhook.id).await?;
            client::delete_channel(base, &key, &webhook.channel_name).await
        }
        .await;
        removed.map_err(|e| relaycast_error(&e, format!("Could not remove @{name}'s webhook.")))?;
        let mut updated = registration;
        updated.webhook = None;
        self.store
            .update(|store| store.update(updated))
            .map_err(|e| RpcError::store(&e))?;
        self.hub.invalidated(Listing::Agents);
        Ok(false)
    }

    /// Sends `text` to the agent through Relaycast, so it takes exactly the
    /// path a teammate's message does: as you when signed in to Agent Relay
    /// (it lands in your one conversation history), otherwise as this
    /// computer's test sender. Returns the message id.
    pub async fn test_message(
        &self,
        name: &str,
        text: Option<&str>,
    ) -> Result<Option<String>, RpcError> {
        let registration = self.registration_named(name)?;
        let body = text
            .map(str::trim)
            .filter(|t| !t.is_empty())
            .unwrap_or(
                "This is a test message from the Agent Relay desktop app. No reply is needed.",
            )
            .to_string();
        let endpoint = Endpoint::Address(registration.current_address(&self.machine_prefix));
        if self.plugins.cloud.account().is_some() {
            let sent = self.send_as_person(&endpoint, &body, None).await?;
            return Ok(sent.message_id);
        }
        let key = self.key_for(&registration).ok_or_else(|| key_gone(name))?;
        let base = &registration.base_url;
        let sender = self.test_sender(base, &key).await?;
        let sent = match client::send_dm(base, &sender.token, &endpoint, &body, None).await {
            Err(error) if crate::relay::node_credential::rejects_credential(&error) => {
                // The sender was removed elsewhere: make a new one, once.
                let id = crate::relay::delivery::policy::MessageRef::of(key.expose());
                let _ = self.store.update(|store| {
                    if let Some(senders) = store.test_senders.as_mut() {
                        senders.remove(&id);
                    }
                });
                let fresh = self.test_sender(base, &key).await?;
                client::send_dm(base, &fresh.token, &endpoint, &body, None).await
            }
            other => other,
        };
        let sent =
            sent.map_err(|e| relaycast_error(&e, "Could not send the test message.".into()))?;
        Ok(sent.message_id)
    }

    async fn test_sender(&self, base: &str, key: &Secret) -> Result<TestSender, RpcError> {
        let workspace = self.relaycast_scope(base, key);
        let id = crate::relay::delivery::policy::MessageRef::of(key.expose());
        if let Some(existing) = self
            .store
            .read(|s| s.test_senders.as_ref().and_then(|t| t.get(&id)).cloned())
        {
            return Ok(existing);
        }
        let mut metadata = Map::new();
        metadata.insert("source".into(), json!("relay-desktop"));
        metadata.insert("role".into(), json!("test-sender"));
        let mut last = None;
        for _ in 0..3 {
            let name = format!("desktop-tester-{}", random_hex(4));
            let result =
                client::register_agent(base, key, &name, &self.machine_prefix, metadata.clone())
                    .await;
            self.observe_relaycast_write_result(&workspace, &result);
            match result {
                Ok(agent) => {
                    let sender = TestSender {
                        name: agent.name,
                        token: agent.token,
                    };
                    let saved = self.store.update(|store| {
                        store
                            .test_senders
                            .get_or_insert_with(Default::default)
                            .insert(id.clone(), sender.clone());
                    });
                    if let Err(error) = saved {
                        self.delete_or_retry(base, key, &sender.name).await;
                        return Err(RpcError::store(&error));
                    }
                    return Ok(sender);
                }
                Err(error) if is_name_taken(&error) => last = Some(error),
                Err(error) => {
                    return Err(relaycast_error(
                        &error,
                        "Could not create a test sender.".into(),
                    ))
                }
            }
        }
        Err(last
            .map(|e| relaycast_error(&e, "Could not create a test sender.".into()))
            .unwrap_or_else(|| {
                RpcError::new(ErrorKind::Internal, "Could not create a test sender.")
            }))
    }

    /// Deliveries in an agent's queue not yet put into its session.
    pub(crate) async fn waiting_deliveries(
        &self,
        registration: &Registration,
    ) -> Result<usize, RpcError> {
        let Some((registration, token)) = self.agent_credential(&registration.name) else {
            // No credential is not an empty queue. A gate launch keeps its
            // token in memory, so a restart cannot read what is still queued.
            return Err(RpcError::new(
                ErrorKind::Refused,
                format!(
                    "Could not read @{}'s messages. Agent Relay has no credential for it.",
                    registration.name
                ),
            ));
        };
        let page = client::deliveries_up_to(&registration.base_url, &token, client::QUEUE_PAGE)
            .await
            .map_err(|e| {
                relaycast_error(
                    &e,
                    format!("Could not read @{}'s messages.", registration.name),
                )
            })?;
        let pending = self.store.read(|store| {
            page.items
                .iter()
                .filter(|d| d.is_pending() && !store.was_handled(&d.id))
                .count()
        });
        // One read is the oldest slice, not the whole queue. Handled
        // entries can fill that slice and hide a later message, so an
        // empty count on a full page is not an empty queue.
        if pending == 0 && !page.complete_order(client::QUEUE_PAGE) {
            return Err(RpcError::new(
                ErrorKind::Refused,
                format!(
                    "Could not read @{}'s messages. The queue page was full or malformed, so a message may still be waiting.",
                    registration.name
                ),
            ));
        }
        Ok(pending)
    }
}
