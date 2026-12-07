use std::sync::{Arc, Mutex};

use pi_ai::auth::ApiKeyCredential;
use pi_ai::providers::faux::{FauxProvider, FauxResponse};
use pi_ai::{ApiProvider, Context, Message, StopReason, UserContent, UserMessage, error_stream};
use tokio_util::sync::CancellationToken;

use super::*;
use crate::agent_session::ModelRuntimeOptions;
use crate::model_resolver::ModelCatalog;

#[tokio::test]
async fn opencode_quota_uses_the_backup_with_unchanged_context() {
    let store = tempfile::tempdir().unwrap();
    let mut options = ModelRuntimeOptions::for_agent_dir(store.path());
    options.oauth = None;
    options.credential_env = Arc::new(|_: &str| None);
    let runtime = Arc::new(ModelRuntime::create(options).await);
    let provider_id = "opencode-go";
    for key in ["test-primary", "test-backup"] {
        let credential = Credential::ApiKey(ApiKeyCredential { key: Some(key.into()), env: None });
        runtime.store_additional_login(provider_id, &credential, &CancellationToken::new()).await.unwrap();
    }
    let model = runtime.find_model(provider_id, "deepseek-v4.1-flash").unwrap();
    let context = Context {
        messages: vec![Message::User(UserMessage {
            content: UserContent::Text("Continue the 3D tree".into()),
            timestamp: 1,
        })],
        ..Context::default()
    };
    let expected = context.messages.clone();
    let faux = FauxProvider::new([FauxResponse::text("Resumed"), FauxResponse::text("Still on backup")]);
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = seen.clone();
    let inner: StreamFn = Arc::new(move |model, context, options| {
        assert_eq!(context.messages, expected);
        let key = options.api_key.as_deref().unwrap();
        record.lock().unwrap().push(key.to_owned());
        match key {
            "test-primary" => error_stream(model, StopReason::Error, "GoUsageLimitError: quota exceeded"),
            "test-backup" => faux.stream(model, context, options),
            _ => panic!("unexpected test credential"),
        }
    });
    let stream = auth_stream_fn(
        runtime,
        Arc::new(SettingsManager::in_memory(serde_json::json!({}))),
        Some(inner),
        Default::default(),
    );
    let first = stream(&model, &context, StreamOptions::default()).result(&model).await;
    let next = stream(&model, &context, StreamOptions::default()).result(&model).await;
    assert_eq!(first.text(), "Resumed");
    assert_eq!(next.text(), "Still on backup");
    assert_eq!(*seen.lock().unwrap(), ["test-primary", "test-backup", "test-backup"]);
}
