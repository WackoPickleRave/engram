use std::path::PathBuf;
use std::sync::RwLock;
use std::time::Duration;

use async_trait::async_trait;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use crate::config::{BarkConfig, SecretString};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NotificationLevel {
    #[default]
    Active,
    TimeSensitive,
    Passive,
    Critical,
}

impl NotificationLevel {
    pub fn as_bark_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::TimeSensitive => "timeSensitive",
            Self::Passive => "passive",
            Self::Critical => "critical",
        }
    }

    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "active" | "normal" | "default" => Some(Self::Active),
            "time_sensitive" | "timesensitive" | "time-sensitive" | "urgent" | "high" => {
                Some(Self::TimeSensitive)
            }
            "passive" | "silent" | "low" => Some(Self::Passive),
            "critical" => Some(Self::Critical),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PhoneNotification {
    pub title: Option<String>,
    pub body: String,
    #[serde(default)]
    pub level: NotificationLevel,
    pub group: Option<String>,
    pub url: Option<String>,
    pub copy: Option<String>,
    pub sound: Option<String>,
}

#[async_trait]
pub trait PhoneNotifier: Send + Sync {
    fn provider_name(&self) -> &'static str;
    fn is_configured(&self) -> bool;
    fn server_url(&self) -> &str;
    fn default_group(&self) -> &str;
    fn notify_background_tasks(&self) -> bool;
    fn update_device_key(&self, _device_key: String) -> anyhow::Result<()> {
        anyhow::bail!("Updating device key is not supported by this provider")
    }
    async fn send(&self, notification: &PhoneNotification) -> anyhow::Result<()>;
}

#[derive(Debug, Serialize, Deserialize)]
struct BarkPersistedSettings {
    device_key: String,
}

pub struct BarkNotifier {
    config: BarkConfig,
    device_key: RwLock<SecretString>,
    settings_file: Option<PathBuf>,
    client: Client,
}

impl BarkNotifier {
    pub fn new(config: BarkConfig) -> anyhow::Result<Self> {
        Self::new_with_settings_file(config, None)
    }

    pub fn new_with_settings_file(
        config: BarkConfig,
        settings_file: Option<PathBuf>,
    ) -> anyhow::Result<Self> {
        let timeout_sec = if config.timeout_sec.is_finite() && config.timeout_sec > 0.0 {
            config.timeout_sec.clamp(1.0, 60.0)
        } else {
            10.0
        };
        let client = Client::builder()
            .timeout(Duration::from_secs_f64(timeout_sec))
            .build()?;

        let mut initial_key = config.device_key.clone();
        if let Some(ref path) = settings_file {
            if let Ok(raw) = std::fs::read_to_string(path) {
                if let Ok(parsed) = serde_json::from_str::<BarkPersistedSettings>(&raw) {
                    initial_key = SecretString::secret(parsed.device_key.trim().to_string());
                }
            }
        }

        Ok(Self {
            config,
            device_key: RwLock::new(initial_key),
            settings_file,
            client,
        })
    }

    fn current_device_key(&self) -> String {
        self.device_key
            .read()
            .map(|g| g.expose().trim().to_string())
            .unwrap_or_default()
    }

    fn persist_device_key(&self, key: &str) -> anyhow::Result<()> {
        let Some(ref path) = self.settings_file else {
            return Ok(());
        };
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let payload = serde_json::to_vec_pretty(&BarkPersistedSettings {
            device_key: key.to_string(),
        })?;
        let tmp = path.with_extension("json.tmp");
        std::fs::write(&tmp, &payload)?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = std::fs::set_permissions(&tmp, std::fs::Permissions::from_mode(0o600));
        }
        std::fs::rename(&tmp, path)?;
        Ok(())
    }

    pub fn push_endpoint(&self) -> String {
        format!("{}/push", self.config.server_url.trim().trim_end_matches('/'))
    }

    pub fn build_payload(&self, notification: &PhoneNotification) -> anyhow::Result<Value> {
        let device_key = self.current_device_key();
        if self.config.server_url.trim().is_empty() || device_key.is_empty() {
            anyhow::bail!(
                "Bark notifier is not configured (set BARK_SERVER_URL and BARK_DEVICE_KEY)"
            );
        }
        let body = notification.body.trim();
        if body.is_empty() {
            anyhow::bail!("Notification body must not be empty");
        }

        let title = notification
            .title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or("ENGRAM");

        let mut payload = json!({
            "device_key": device_key,
            "title": title,
            "body": body,
            "level": notification.level.as_bark_str(),
            "isArchive": "1",
        });

        let obj = payload.as_object_mut().expect("json object");

        let group = notification
            .group
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let def = self.config.default_group.trim();
                if def.is_empty() {
                    None
                } else {
                    Some(def)
                }
            });
        if let Some(g) = group {
            obj.insert("group".to_string(), Value::String(g.to_string()));
        }

        let sound = notification
            .sound
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .or_else(|| {
                let def = self.config.default_sound.trim();
                if def.is_empty() {
                    None
                } else {
                    Some(def)
                }
            });
        if let Some(s) = sound {
            obj.insert("sound".to_string(), Value::String(s.to_string()));
        }

        if let Some(url) = notification
            .url
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("url".to_string(), Value::String(url.to_string()));
        }

        if let Some(copy) = notification
            .copy
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            obj.insert("copy".to_string(), Value::String(copy.to_string()));
        }

        Ok(payload)
    }
}

#[async_trait]
impl PhoneNotifier for BarkNotifier {
    fn provider_name(&self) -> &'static str {
        "bark"
    }

    fn is_configured(&self) -> bool {
        !self.config.server_url.trim().is_empty() && !self.current_device_key().is_empty()
    }

    fn server_url(&self) -> &str {
        self.config.server_url.trim()
    }

    fn default_group(&self) -> &str {
        self.config.default_group.trim()
    }

    fn notify_background_tasks(&self) -> bool {
        self.config.notify_background_tasks
    }

    fn update_device_key(&self, device_key: String) -> anyhow::Result<()> {
        let trimmed = device_key.trim().to_string();
        self.persist_device_key(&trimmed)?;
        if let Ok(mut guard) = self.device_key.write() {
            *guard = SecretString::secret(trimmed);
        }
        Ok(())
    }

    async fn send(&self, notification: &PhoneNotification) -> anyhow::Result<()> {
        let payload = self.build_payload(notification)?;
        let endpoint = self.push_endpoint();
        let resp = self.client.post(&endpoint).json(&payload).send().await?;
        let status = resp.status();
        let text = resp.text().await.unwrap_or_default();

        if !status.is_success() {
            anyhow::bail!("Bark HTTP {status}: {text}");
        }
        if let Ok(parsed) = serde_json::from_str::<Value>(&text) {
            if let Some(code) = parsed.get("code").and_then(|v| v.as_i64()) {
                if code != 200 {
                    let msg = parsed
                        .get("message")
                        .and_then(|v| v.as_str())
                        .unwrap_or("unknown error");
                    anyhow::bail!("Bark error code {code}: {msg}");
                }
            }
        }
        Ok(())
    }
}

pub fn format_task_phone_notification(
    title: &str,
    status: &str,
    summary: &str,
) -> PhoneNotification {
    let clean_title = title.trim();
    let heading = match status {
        "failed" => format!("Ошибка задачи: {clean_title}"),
        "waiting_approval" => format!("Требуется подтверждение: {clean_title}"),
        "cancelled" => format!("Задача отменена: {clean_title}"),
        _ => format!("Готово: {clean_title}"),
    };
    let clean_summary = summary.trim();
    let body = if clean_summary.is_empty() {
        match status {
            "failed" => format!("Фоновая задача «{clean_title}» завершилась с ошибкой."),
            "waiting_approval" => {
                format!("Фоновая задача «{clean_title}» ждёт вашего подтверждения.")
            }
            "cancelled" => format!("Фоновая задача «{clean_title}» отменена."),
            _ => format!("Фоновая задача «{clean_title}» завершена."),
        }
    } else {
        clean_summary.to_string()
    };
    let level = if status == "failed" || status == "waiting_approval" {
        NotificationLevel::TimeSensitive
    } else {
        NotificationLevel::Active
    };

    PhoneNotification {
        title: Some(heading),
        body,
        level,
        group: None,
        url: None,
        copy: None,
        sound: None,
    }
}

pub fn format_choice_phone_notification(
    question: Option<&str>,
    options: &[String],
    admin_url: Option<&str>,
) -> PhoneNotification {
    let q = question
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or("Ассистент предлагает выбрать вариант:");

    let mut lines = Vec::new();
    lines.push(q.to_string());
    for opt in options.iter().take(5) {
        let trimmed = opt.trim();
        if !trimmed.is_empty() {
            lines.push(format!("• {trimmed}"));
        }
    }
    let body = crate::state::truncate_utf8_bytes(&lines.join("\n"), 360);

    PhoneNotification {
        title: Some("ENGRAM — Нужен ваш выбор".to_string()),
        body,
        level: NotificationLevel::TimeSensitive,
        group: Some("engram-choices".to_string()),
        url: admin_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToString::to_string),
        copy: None,
        sound: None,
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use axum::http::StatusCode;
    use axum::routing::post;
    use axum::{Json, Router};
    use tokio::net::TcpListener;
    use tokio::sync::Mutex;

    use super::*;
    use crate::config::SecretString;

    fn sample_config(server_url: &str, device_key: &str) -> BarkConfig {
        BarkConfig {
            server_url: server_url.to_string(),
            public_hosts: Vec::new(),
            device_key: SecretString::secret(device_key),
            default_group: "ENGRAM".to_string(),
            default_sound: "bell".to_string(),
            notify_background_tasks: true,
            timeout_sec: 5.0,
        }
    }

    #[test]
    fn test_build_payload_defaults_and_validation() {
        let unconfigured = BarkNotifier::new(sample_config("http://engram-bark:8080", "")).unwrap();
        assert!(!unconfigured.is_configured());
        assert!(unconfigured
            .build_payload(&PhoneNotification {
                body: "hello".into(),
                ..Default::default()
            })
            .is_err());

        let notifier = BarkNotifier::new(sample_config("http://engram-bark:8080/", "devkey123")).unwrap();
        assert!(notifier.is_configured());
        assert_eq!(notifier.push_endpoint(), "http://engram-bark:8080/push");

        assert!(notifier
            .build_payload(&PhoneNotification {
                body: "   ".into(),
                ..Default::default()
            })
            .is_err());

        let payload = notifier
            .build_payload(&PhoneNotification {
                title: None,
                body: "Купить молоко".into(),
                level: NotificationLevel::TimeSensitive,
                group: None,
                url: Some("https://example.com".into()),
                copy: Some("123456".into()),
                sound: None,
            })
            .unwrap();
        assert_eq!(payload["device_key"], "devkey123");
        assert_eq!(payload["title"], "ENGRAM");
        assert_eq!(payload["body"], "Купить молоко");
        assert_eq!(payload["level"], "timeSensitive");
        assert_eq!(payload["group"], "ENGRAM");
        assert_eq!(payload["sound"], "bell");
        assert_eq!(payload["url"], "https://example.com");
        assert_eq!(payload["copy"], "123456");
        assert_eq!(payload["isArchive"], "1");
    }

    #[test]
    fn test_format_task_phone_notification_priority_and_fallback() {
        let ok_msg = format_task_phone_notification("Отчёт", "completed", "Все тесты зелёные");
        assert_eq!(ok_msg.title.as_deref(), Some("Готово: Отчёт"));
        assert_eq!(ok_msg.body, "Все тесты зелёные");
        assert_eq!(ok_msg.level, NotificationLevel::Active);

        let fail_msg = format_task_phone_notification("Деплой", "failed", "");
        assert_eq!(fail_msg.title.as_deref(), Some("Ошибка задачи: Деплой"));
        assert_eq!(fail_msg.level, NotificationLevel::TimeSensitive);
        assert!(fail_msg.body.contains("ошибкой"));
    }

    #[tokio::test]
    async fn test_bark_notifier_send_success_and_error() {
        let received: Arc<Mutex<Vec<Value>>> = Arc::new(Mutex::new(Vec::new()));
        let rec_clone = Arc::clone(&received);

        let app = Router::new().route(
            "/push",
            post(move |Json(payload): Json<Value>| {
                let rec = Arc::clone(&rec_clone);
                async move {
                    let body_str = payload["body"].as_str().unwrap_or("").to_string();
                    rec.lock().await.push(payload);
                    if body_str == "fail_code" {
                        (
                            StatusCode::OK,
                            Json(json!({ "code": 400, "message": "invalid device key" })),
                        )
                    } else if body_str == "fail_http" {
                        (
                            StatusCode::INTERNAL_SERVER_ERROR,
                            Json(json!({ "code": 500, "message": "boom" })),
                        )
                    } else {
                        (
                            StatusCode::OK,
                            Json(json!({ "code": 200, "message": "success" })),
                        )
                    }
                }
            }),
        );

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server_task = tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let notifier = BarkNotifier::new(sample_config(
            &format!("http://127.0.0.1:{port}"),
            "my-secret-key",
        ))
        .unwrap();

        notifier
            .send(&PhoneNotification {
                title: Some("ENGRAM".into()),
                body: "Тестовый пуш".into(),
                level: NotificationLevel::Active,
                ..Default::default()
            })
            .await
            .expect("push should succeed");

        let err_code = notifier
            .send(&PhoneNotification {
                body: "fail_code".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err_code.to_string().contains("400"));

        let err_http = notifier
            .send(&PhoneNotification {
                body: "fail_http".into(),
                ..Default::default()
            })
            .await
            .unwrap_err();
        assert!(err_http.to_string().contains("500"));

        let captured = received.lock().await;
        assert_eq!(captured.len(), 3);
        assert_eq!(captured[0]["device_key"], "my-secret-key");
        assert_eq!(captured[0]["body"], "Тестовый пуш");

        server_task.abort();
    }

    #[test]
    fn format_choice_notification_includes_question_and_options() {
        let opts = vec!["Вариант А".to_string(), "Вариант Б".to_string()];
        let msg = format_choice_phone_notification(
            Some("Что включить?"),
            &opts,
            Some("http://192.168.1.10:8092/"),
        );
        assert_eq!(msg.title.as_deref(), Some("ENGRAM — Нужен ваш выбор"));
        assert_eq!(msg.level, NotificationLevel::TimeSensitive);
        assert_eq!(msg.group.as_deref(), Some("engram-choices"));
        assert_eq!(msg.url.as_deref(), Some("http://192.168.1.10:8092/"));
        assert!(msg.body.contains("Что включить?"));
        assert!(msg.body.contains("• Вариант А"));
        assert!(msg.body.contains("• Вариант Б"));
    }

    #[test]
    fn test_bark_device_key_update_and_persistence() {
        let tmp = tempfile::tempdir().unwrap();
        let settings_path = tmp.path().join("bark_settings.json");

        let notifier = BarkNotifier::new_with_settings_file(
            sample_config("http://127.0.0.1:8085", ""),
            Some(settings_path.clone()),
        )
        .unwrap();
        assert!(!notifier.is_configured());

        notifier.update_device_key("  bark-live-key  ".to_string()).unwrap();
        assert!(notifier.is_configured());
        let payload = notifier
            .build_payload(&PhoneNotification {
                body: "hello".into(),
                ..Default::default()
            })
            .unwrap();
        assert_eq!(payload["device_key"], "bark-live-key");

        // Reloading from disk picks up the saved device key
        let reloaded = BarkNotifier::new_with_settings_file(
            sample_config("http://127.0.0.1:8085", ""),
            Some(settings_path.clone()),
        )
        .unwrap();
        assert!(reloaded.is_configured());

        // Clearing persists empty key
        reloaded.update_device_key("".to_string()).unwrap();
        assert!(!reloaded.is_configured());
    }
}
