//! Turns a request's thinking effort into the form a deployment's engine takes.
//!
//! A deployment whose configuration declares its thinking gets a binding step that picks the
//! model's own level for the requested one, rounding up, or its off form, and then lets the
//! engine's adapter write that choice as chat template settings. The choice depends only on the
//! request and the declaration, so one request gets the same level on every engine. Clients that
//! set thinking through their own template settings keep them whole. The helpers at the end let
//! adapters say at catalog load which declared template values their engine can't take.

use std::{collections::BTreeMap, sync::Arc};

use dotcore_proto::dotcore::{
    catalog::v1::{ThinkingDeclaration, ThinkingEffort, ThinkingLevel, thinking_declaration},
    inference::v1::{ChatRequest, DecisionRequest},
};
use serde_json::{Value, value::RawValue};

use super::definition::EngineDefinition;
use crate::{
    inference::{
        DecisionResponse, EngineInvoker, InferenceAttempt, InferenceAttemptDisposition,
        InferenceCancellation, InferenceError, InferenceFuture, InvalidRequest,
    },
    router::request_controls,
};

/// OpenAI's effort level names, weakest to strongest, which every effort-aware engine knows.
pub(crate) const WELL_KNOWN_EFFORTS: [&str; 7] =
    ["none", "minimal", "low", "medium", "high", "xhigh", "max"];

/// The well-known names and `off`: what engines that read effort through their own name table know.
pub(crate) const WELL_KNOWN_EFFORTS_AND_OFF: [&str; 8] = [
    "none", "minimal", "low", "medium", "high", "xhigh", "max", "off",
];

/// Template settings key that switches thinking on or off.
const ENABLE_THINKING: &str = "enable_thinking";

/// Template settings key that names the thinking effort.
const REASONING_EFFORT: &str = "reasoning_effort";

/// Request field holding the client's chat template settings.
const CHAT_TEMPLATE_KWARGS: &str = "chat_template_kwargs";

/// Chat invoker of a deployment with a thinking declaration: it writes each request's thinking
/// effort in its engine's form before the engine binding underneath sends it.
pub(crate) struct ThinkingInvoker {
    inner: Arc<dyn EngineInvoker>,
    declaration: ThinkingDeclaration,
    engine: &'static dyn EngineDefinition,
}

impl ThinkingInvoker {
    /// Wraps the `inner` binding of a deployment whose configuration declares `declaration`,
    /// writing choices the way `engine` takes them.
    pub(crate) fn bind(
        inner: Arc<dyn EngineInvoker>,
        declaration: ThinkingDeclaration,
        engine: &'static dyn EngineDefinition,
    ) -> Arc<dyn EngineInvoker> {
        Arc::new(Self {
            inner,
            declaration,
            engine,
        })
    }
}

impl EngineInvoker for ThinkingInvoker {
    fn invoke<'a>(
        &'a self,
        mut request: ChatRequest,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, InferenceAttempt> {
        if let Err(invalid) = apply(&mut request, &self.declaration, self.engine) {
            return Box::pin(std::future::ready(InferenceAttempt::failed(
                InferenceAttemptDisposition::NonRetryable,
                InferenceError::InvalidRequest(invalid),
            )));
        }
        self.inner.invoke(request, cancellation)
    }

    fn invoke_decision<'a>(
        &'a self,
        request: DecisionRequest,
        cancellation: InferenceCancellation,
    ) -> InferenceFuture<'a, InferenceAttempt<DecisionResponse>> {
        self.inner.invoke_decision(request, cancellation)
    }
}

/// What the binding asks of the model's thinking for one request.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ThinkingChoice<'a> {
    /// Think at the level the template names with this value.
    Level(&'a str),

    /// Turn thinking off, with the template's off value when it has one.
    Off(Option<&'a str>),

    /// Turn thinking on at the template's default level.
    On,
}

/// Chat template settings one choice writes, each a key and its value.
pub(crate) type TemplateSettings = Vec<(&'static str, Value)>;

/// The shared way to write a choice as chat template settings: the on and off switch, with the
/// template's effort value beside it when the choice names one.
pub(crate) fn template_settings(choice: ThinkingChoice<'_>) -> TemplateSettings {
    match choice {
        ThinkingChoice::Level(value) => vec![
            (ENABLE_THINKING, Value::Bool(true)),
            (REASONING_EFFORT, Value::from(value)),
        ],
        ThinkingChoice::Off(Some(value)) => vec![
            (ENABLE_THINKING, Value::Bool(false)),
            (REASONING_EFFORT, Value::from(value)),
        ],
        ThinkingChoice::Off(None) => vec![(ENABLE_THINKING, Value::Bool(false))],
        ThinkingChoice::On => vec![(ENABLE_THINKING, Value::Bool(true))],
    }
}

/// Every template value an effort declaration names: its levels' values, then its off value.
pub(crate) fn declared_values(effort: &ThinkingEffort) -> impl Iterator<Item = &str> {
    effort
        .levels
        .iter()
        .map(|level| level.value.as_str())
        .chain(effort.off.as_deref())
}

/// The `values` outside `accepted`, in order.
pub(crate) fn values_outside<'a>(
    values: impl Iterator<Item = &'a str>,
    accepted: &[&str],
) -> Vec<&'a str> {
    values.filter(|value| !accepted.contains(value)).collect()
}

/// Rewrites `request` for a deployment declaring `declaration` on `engine`: the requested level
/// leaves the request, and its choice joins the client's template settings. A request without a
/// level is left as is, and so are template settings in which the client sets thinking itself.
fn apply(
    request: &mut ChatRequest,
    declaration: &ThinkingDeclaration,
    engine: &dyn EngineDefinition,
) -> Result<(), InvalidRequest> {
    let Some(requested) = request
        .generation_controls
        .as_ref()
        .and_then(|controls| controls.reasoning_effort.clone())
    else {
        return Ok(());
    };
    let mut extensions = request_controls::request_extensions(request)?;
    // Null settings, and null thinking keys inside them, count as unset.
    let client_settings = extensions
        .get(CHAT_TEMPLATE_KWARGS)
        .map(|settings| {
            serde_json::from_str::<Option<BTreeMap<String, Box<RawValue>>>>(settings.get())
        })
        .transpose()
        .map(Option::flatten)
        .map(|settings| {
            settings.map(|mut settings| {
                settings.retain(|key, value| {
                    !matches!(key.as_str(), ENABLE_THINKING | REASONING_EFFORT)
                        || value.get() != "null"
                });
                settings
            })
        });
    let client_sets_thinking = client_settings.as_ref().is_ok_and(|settings| {
        settings.as_ref().is_some_and(|settings| {
            settings.contains_key(ENABLE_THINKING) || settings.contains_key(REASONING_EFFORT)
        })
    });
    let choice = if client_sets_thinking {
        None
    } else {
        let Some(choice) = choose(declaration, &requested)? else {
            return Ok(());
        };
        Some(choice)
    };
    if let Some(controls) = request.generation_controls.as_mut() {
        controls.reasoning_effort = None;
    }
    let Some(choice) = choice else {
        return Ok(());
    };

    let mut settings = client_settings
        .map_err(|_| InvalidRequest::invalid_field(Some(CHAT_TEMPLATE_KWARGS)))?
        .unwrap_or_default();
    for (key, value) in engine.thinking_template_settings(choice) {
        settings.insert(key.to_owned(), raw(&value));
    }
    extensions.insert(CHAT_TEMPLATE_KWARGS.to_owned(), raw(&settings));
    request.request_extensions_json = request_controls::extensions_json(&extensions);
    Ok(())
}

/// Picks the model's thinking for a `requested` effort, or nothing for a declaration without a
/// control. A well-known level rounds up to the weakest declared level at least as strong, or the
/// strongest; `none` is the off form, or the weakest level when the model can't turn thinking off.
/// Any other value must be one of the declared template values.
fn choose<'a>(
    declaration: &'a ThinkingDeclaration,
    requested: &str,
) -> Result<Option<ThinkingChoice<'a>>, InvalidRequest> {
    let invalid = || InvalidRequest::invalid_field(Some(REASONING_EFFORT));
    let choice = match &declaration.control {
        None => return Ok(None),
        Some(thinking_declaration::Control::Toggle(_)) => match well_known(requested) {
            Some(None) => ThinkingChoice::Off(None),
            Some(Some(_)) => ThinkingChoice::On,
            None => return Err(invalid()),
        },
        Some(thinking_declaration::Control::Effort(effort)) => {
            let (Some(weakest), Some(strongest)) = (effort.levels.first(), effort.levels.last())
            else {
                return Ok(None);
            };
            match well_known(requested) {
                Some(None) => effort
                    .off
                    .as_deref()
                    .map_or(ThinkingChoice::Level(&weakest.value), |off| {
                        ThinkingChoice::Off(Some(off))
                    }),
                Some(Some(level)) => ThinkingChoice::Level(
                    &effort
                        .levels
                        .iter()
                        .find(|declared| declared.level >= level as i32)
                        .unwrap_or(strongest)
                        .value,
                ),
                None => {
                    if let Some(declared) = effort
                        .levels
                        .iter()
                        .find(|declared| declared.value == requested)
                    {
                        ThinkingChoice::Level(&declared.value)
                    } else if let Some(off) = effort.off.as_deref().filter(|off| *off == requested)
                    {
                        ThinkingChoice::Off(Some(off))
                    } else {
                        return Err(invalid());
                    }
                }
            }
        }
    };
    Ok(Some(choice))
}

/// The well-known effort `name`: `Some(None)` for `none`, the level for the others, and `None`
/// for any other value.
fn well_known(name: &str) -> Option<Option<ThinkingLevel>> {
    Some(match name {
        "none" => None,
        "minimal" => Some(ThinkingLevel::Minimal),
        "low" => Some(ThinkingLevel::Low),
        "medium" => Some(ThinkingLevel::Medium),
        "high" => Some(ThinkingLevel::High),
        "xhigh" => Some(ThinkingLevel::Xhigh),
        "max" => Some(ThinkingLevel::Max),
        _ => return None,
    })
}

/// `value` as raw JSON text.
fn raw(value: &impl serde::Serialize) -> Box<RawValue> {
    serde_json::value::to_raw_value(value).expect("template settings serialize as JSON")
}

#[cfg(test)]
mod tests {
    use dotcore_proto::dotcore::{
        catalog::v1::{ThinkingEffortLevel, ThinkingToggle},
        engine::v1::EngineKind,
        inference::v1::{ChatGenerationControls, ChatMessage, ChatMessageRole, chat_message},
    };
    use tokio::{
        io::{AsyncReadExt, AsyncWriteExt},
        sync::watch,
    };

    use super::*;
    use crate::{
        inference::{InferenceResponse, InvalidRequestCategory},
        model::engine::definition::definition,
    };

    #[test]
    fn well_known_levels_round_up_to_each_declarations_closest_level() {
        let expected: [(&str, [ThinkingChoice<'_>; 3]); 7] = [
            (
                "none",
                [
                    ThinkingChoice::Off(Some("off")),
                    ThinkingChoice::Level("low"),
                    ThinkingChoice::Off(None),
                ],
            ),
            (
                "minimal",
                [
                    ThinkingChoice::Level("low"),
                    ThinkingChoice::Level("low"),
                    ThinkingChoice::On,
                ],
            ),
            (
                "low",
                [
                    ThinkingChoice::Level("low"),
                    ThinkingChoice::Level("low"),
                    ThinkingChoice::On,
                ],
            ),
            (
                "medium",
                [
                    ThinkingChoice::Level("high"),
                    ThinkingChoice::Level("medium"),
                    ThinkingChoice::On,
                ],
            ),
            (
                "high",
                [
                    ThinkingChoice::Level("high"),
                    ThinkingChoice::Level("high"),
                    ThinkingChoice::On,
                ],
            ),
            (
                "xhigh",
                [
                    ThinkingChoice::Level("xhigh"),
                    ThinkingChoice::Level("high"),
                    ThinkingChoice::On,
                ],
            ),
            (
                "max",
                [
                    ThinkingChoice::Level("xhigh"),
                    ThinkingChoice::Level("high"),
                    ThinkingChoice::On,
                ],
            ),
        ];
        let declarations = [qwen_like(), without_off(), toggle()];

        for (requested, choices) in expected {
            for (declaration, choice) in declarations.iter().zip(choices) {
                assert_eq!(
                    choose(declaration, requested),
                    Ok(Some(choice)),
                    "{requested} on {declaration:?}"
                );
            }
        }
    }

    #[test]
    fn other_values_must_be_declared_template_values() {
        let own_names = effort(
            &[(ThinkingLevel::Low, "quick"), (ThinkingLevel::High, "deep")],
            Some("quiet"),
        );
        let invalid = Err(InvalidRequest::invalid_field(Some("reasoning_effort")));

        assert_eq!(
            choose(&qwen_like(), "off"),
            Ok(Some(ThinkingChoice::Off(Some("off"))))
        );
        assert_eq!(
            choose(&own_names, "deep"),
            Ok(Some(ThinkingChoice::Level("deep")))
        );
        assert_eq!(
            choose(&own_names, "quiet"),
            Ok(Some(ThinkingChoice::Off(Some("quiet"))))
        );
        assert_eq!(
            choose(&own_names, "medium"),
            Ok(Some(ThinkingChoice::Level("deep")))
        );
        assert_eq!(choose(&own_names, "turbo"), invalid);
        assert_eq!(choose(&without_off(), "off"), invalid);
        assert_eq!(choose(&toggle(), "off"), invalid);
        assert_eq!(choose(&qwen_like(), "Medium"), invalid);
    }

    #[test]
    fn the_shared_writer_and_ninfer_write_each_choice_as_template_settings() {
        let shared = definition(EngineKind::Vllm as i32).expect("vLLM");
        let ninfer = definition(EngineKind::Ninfer as i32).expect("ninfer");
        let written = |engine: &dyn EngineDefinition, choice| {
            Value::Object(
                engine
                    .thinking_template_settings(choice)
                    .into_iter()
                    .map(|(key, value)| (key.to_owned(), value))
                    .collect(),
            )
        };

        for engine in [shared, ninfer] {
            assert_eq!(
                written(engine, ThinkingChoice::Level("high")),
                serde_json::json!({"enable_thinking": true, "reasoning_effort": "high"}),
                "{}",
                engine.name()
            );
            assert_eq!(
                written(engine, ThinkingChoice::On),
                serde_json::json!({"enable_thinking": true}),
                "{}",
                engine.name()
            );
        }
        assert_eq!(
            written(shared, ThinkingChoice::Off(Some("off"))),
            serde_json::json!({"enable_thinking": false, "reasoning_effort": "off"})
        );
        assert_eq!(
            written(shared, ThinkingChoice::Off(None)),
            serde_json::json!({"enable_thinking": false})
        );
        for off in [Some("off"), None] {
            assert_eq!(
                written(ninfer, ThinkingChoice::Off(off)),
                serde_json::json!({"enable_thinking": false, "reasoning_effort": "none"}),
                "{off:?}"
            );
        }
    }

    #[test]
    fn the_choice_joins_the_client_template_settings_and_replaces_the_requested_level() {
        let vllm = definition(EngineKind::Vllm as i32).expect("vLLM");
        let apply_to = |level: Option<&str>, extensions: Option<&str>| {
            let mut request = chat(level, extensions);
            apply(&mut request, &qwen_like(), vllm).map(|()| {
                (
                    request
                        .generation_controls
                        .and_then(|controls| controls.reasoning_effort),
                    request.request_extensions_json,
                )
            })
        };

        assert_eq!(
            apply_to(Some("medium"), Some(r#"{"top_k":20,"chat_template_kwargs":{"preserve_thinking":true}}"#)),
            Ok((
                None,
                Some(r#"{"chat_template_kwargs":{"enable_thinking":true,"preserve_thinking":true,"reasoning_effort":"high"},"top_k":20}"#.to_owned())
            ))
        );
        assert_eq!(
            apply_to(Some("none"), None),
            Ok((
                None,
                Some(r#"{"chat_template_kwargs":{"enable_thinking":false,"reasoning_effort":"off"}}"#.to_owned())
            ))
        );
        assert_eq!(
            apply_to(None, Some(r#"{"top_k":20}"#)),
            Ok((None, Some(r#"{"top_k":20}"#.to_owned()))),
            "no level adds nothing"
        );
        let client =
            r#"{"chat_template_kwargs":{"enable_thinking":true,"preserve_thinking":true}}"#;
        assert_eq!(
            apply_to(Some("none"), Some(client)),
            Ok((None, Some(client.to_owned()))),
            "client thinking settings stay whole"
        );
        assert_eq!(
            apply_to(Some("medium"), Some(r#"{"chat_template_kwargs":null}"#)),
            Ok((
                None,
                Some(r#"{"chat_template_kwargs":{"enable_thinking":true,"reasoning_effort":"high"}}"#.to_owned())
            )),
            "null settings are unset"
        );
        assert_eq!(
            apply_to(
                Some("medium"),
                Some(r#"{"chat_template_kwargs":{"enable_thinking":null,"reasoning_effort":null,"preserve_thinking":null}}"#)
            ),
            Ok((
                None,
                Some(r#"{"chat_template_kwargs":{"enable_thinking":true,"preserve_thinking":null,"reasoning_effort":"high"}}"#.to_owned())
            )),
            "null thinking keys are unset and replaced"
        );
        let toggle_with_null = r#"{"chat_template_kwargs":{"reasoning_effort":null}}"#;
        let mut request = chat(Some("high"), Some(toggle_with_null));
        assert_eq!(apply(&mut request, &toggle(), vllm), Ok(()));
        assert_eq!(
            request.request_extensions_json.as_deref(),
            Some(r#"{"chat_template_kwargs":{"enable_thinking":true}}"#),
            "a null thinking key Dotcore doesn't write is dropped"
        );
        assert_eq!(
            apply_to(Some("turbo"), None),
            Err(InvalidRequest::invalid_field(Some("reasoning_effort")))
        );
        assert_eq!(
            apply_to(Some("high"), Some(r#"{"chat_template_kwargs":[1]}"#)),
            Err(InvalidRequest::invalid_field(Some("chat_template_kwargs")))
        );
    }

    #[tokio::test]
    async fn each_engine_receives_the_choice_in_its_form_and_no_requested_level() {
        let shared = |effort: &str| serde_json::json!({"enable_thinking": effort != "off", "reasoning_effort": effort});
        for kind in [EngineKind::Vllm, EngineKind::LlamaCpp, EngineKind::Ninfer] {
            for (requested, expected) in [
                ("medium", shared("high")),
                (
                    "none",
                    if kind == EngineKind::Ninfer {
                        serde_json::json!({"enable_thinking": false, "reasoning_effort": "none"})
                    } else {
                        shared("off")
                    },
                ),
            ] {
                let sent = send_through_binding(kind, chat(Some(requested), None)).await;

                assert_eq!(
                    sent,
                    serde_json::json!({
                        "model": "served-model",
                        "messages": [{"role": "user", "content": "hello"}],
                        "stream": false,
                        "chat_template_kwargs": expected,
                    }),
                    "{kind:?} {requested}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_undeclared_value_fails_as_an_invalid_request_before_the_engine() {
        let engine = definition(EngineKind::Vllm as i32).expect("vLLM");
        let invoker = ThinkingInvoker::bind(
            engine
                .transport_factory()
                .bind_loopback(1, "served-model".to_owned()),
            qwen_like(),
            engine,
        );
        let (_client, _route, cancellation) = uncancelled();

        let attempt = invoker
            .invoke(chat(Some("turbo"), None), cancellation)
            .await;

        let InferenceAttempt::Failed {
            disposition,
            error: InferenceError::InvalidRequest(invalid),
        } = attempt
        else {
            panic!("invalid request expected");
        };
        assert_eq!(disposition, InferenceAttemptDisposition::NonRetryable);
        assert_eq!(invalid.category, InvalidRequestCategory::InvalidField);
        assert_eq!(invalid.param, Some("reasoning_effort"));
    }

    /// Qwen4-like levels with an off value.
    fn qwen_like() -> ThinkingDeclaration {
        effort(
            &[
                (ThinkingLevel::Low, "low"),
                (ThinkingLevel::High, "high"),
                (ThinkingLevel::Xhigh, "xhigh"),
            ],
            Some("off"),
        )
    }

    /// Levels of a model that can't turn thinking off.
    fn without_off() -> ThinkingDeclaration {
        effort(
            &[
                (ThinkingLevel::Low, "low"),
                (ThinkingLevel::Medium, "medium"),
                (ThinkingLevel::High, "high"),
            ],
            None,
        )
    }

    fn toggle() -> ThinkingDeclaration {
        ThinkingDeclaration {
            control: Some(thinking_declaration::Control::Toggle(ThinkingToggle {})),
        }
    }

    fn effort(levels: &[(ThinkingLevel, &str)], off: Option<&str>) -> ThinkingDeclaration {
        ThinkingDeclaration {
            control: Some(thinking_declaration::Control::Effort(ThinkingEffort {
                levels: levels
                    .iter()
                    .map(|(level, value)| ThinkingEffortLevel {
                        level: *level as i32,
                        value: (*value).to_owned(),
                    })
                    .collect(),
                off: off.map(str::to_owned),
            })),
        }
    }

    fn chat(level: Option<&str>, extensions: Option<&str>) -> ChatRequest {
        ChatRequest {
            model_id: "fixture-route".to_owned(),
            messages: vec![ChatMessage {
                role: ChatMessageRole::User as i32,
                content: Some(chat_message::Content::TextContent("hello".to_owned())),
                ..Default::default()
            }],
            stream: Some(false),
            generation_controls: level.map(|level| ChatGenerationControls {
                reasoning_effort: Some(level.to_owned()),
                ..Default::default()
            }),
            request_extensions_json: extensions.map(str::to_owned),
            ..Default::default()
        }
    }

    /// Sends `request` through a thinking-declaring binding of the `kind` engine's loopback
    /// transport and returns the JSON body the engine received.
    async fn send_through_binding(kind: EngineKind, request: ChatRequest) -> Value {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("engine listener");
        let port = listener.local_addr().expect("engine address").port();
        let engine = tokio::spawn(async move {
            let (mut connection, _) = listener.accept().await.expect("engine connection");
            let body = read_body(&mut connection).await;
            connection
                .write_all(COMPLETION)
                .await
                .expect("engine response");
            body
        });
        let definition = definition(kind as i32).expect("engine definition");
        let invoker = ThinkingInvoker::bind(
            definition
                .transport_factory()
                .bind_loopback(port, "served-model".to_owned()),
            qwen_like(),
            definition,
        );
        let (_client, _route, cancellation) = uncancelled();

        let attempt = invoker.invoke(request, cancellation).await;

        assert!(
            matches!(
                attempt,
                InferenceAttempt::Response(InferenceResponse::Complete(_))
            ),
            "{kind:?} completion"
        );
        serde_json::from_slice(&engine.await.expect("engine task")).expect("JSON request body")
    }

    /// Reads one HTTP request from `connection` and returns its body.
    async fn read_body(connection: &mut tokio::net::TcpStream) -> Vec<u8> {
        let mut received = Vec::new();
        let mut buffer = [0; 4096];
        loop {
            let read = connection.read(&mut buffer).await.expect("request bytes");
            assert_ne!(read, 0, "request ended early");
            received.extend_from_slice(&buffer[..read]);
            let Some(head_end) = received.windows(4).position(|window| window == b"\r\n\r\n")
            else {
                continue;
            };
            let head = String::from_utf8_lossy(&received[..head_end]).to_ascii_lowercase();
            let length = head
                .lines()
                .find_map(|line| line.strip_prefix("content-length:"))
                .map(|value| value.trim().parse::<usize>().expect("content length"))
                .expect("content length header");
            if received.len() >= head_end + 4 + length {
                return received[head_end + 4..head_end + 4 + length].to_vec();
            }
        }
    }

    fn uncancelled() -> (
        watch::Sender<Option<crate::inference::InferenceCancellationReason>>,
        watch::Sender<Option<crate::inference::InferenceCancellationReason>>,
        InferenceCancellation,
    ) {
        let (client, client_receiver) = watch::channel(None);
        let (route, route_receiver) = watch::channel(None);
        (
            client,
            route,
            InferenceCancellation::new(client_receiver, route_receiver),
        )
    }

    const COMPLETION: &[u8] = b"HTTP/1.1 200 OK\r\nContent-Type: application/json\r\nConnection: close\r\nContent-Length: 165\r\n\r\n{\"id\":\"c\",\"object\":\"chat.completion\",\"created\":1,\"model\":\"served-model\",\"choices\":[{\"index\":0,\"message\":{\"role\":\"assistant\",\"content\":\"hi\"},\"finish_reason\":\"stop\"}]}";
}
