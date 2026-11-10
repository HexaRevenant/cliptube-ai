mod prompts;
mod text;

use std::fmt;
use std::sync::OnceLock;

use serde::Deserialize;
use thiserror::Error;
use tokio::time::{Duration, sleep};
use tracing::{info, warn};

use self::{
    prompts::{build_chat_text, build_chunk_prompt, build_combine_prompt, build_final_prompt},
    text::{
        clean_transcript, dedup_items, limit_chars, normalize_text, select_relevant_sentences,
        split_into_chunks_reporting,
    },
};
use crate::transcript::TranscriptBundle;

/// Default chat completions endpoint for OpenCode Go (official docs).
pub const OPENCODE_DEFAULT_CHAT_URL: &str =
    "https://opencode.ai/inference/go/openai/v1/chat/completions";
/// Default models endpoint for OpenCode Go (official docs).
pub const OPENCODE_DEFAULT_MODELS_URL: &str = "https://opencode.ai/inference/go/v1/models";

/// AI backend used to build summaries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum AiProvider {
    #[default]
    Ollama,
    OpenCode,
}

impl AiProvider {
    /// Every supported provider, in UI order.
    pub const ALL: [Self; 2] = [Self::Ollama, Self::OpenCode];

    /// Stable, persisted identifier (`AI_PROVIDER` values).
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ollama => "ollama",
            Self::OpenCode => "opencode",
        }
    }

    /// Parse a provider name, trimmed and case-insensitive.
    pub fn from_str(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "ollama" => Some(Self::Ollama),
            "opencode" => Some(Self::OpenCode),
            _ => None,
        }
    }

    /// Human label for the UI.
    pub fn label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::OpenCode => "OpenCode Go",
        }
    }

    /// Short provider name used inside messages and logs.
    fn short_name(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama",
            Self::OpenCode => "OpenCode",
        }
    }

    /// Provider description used in generated status text.
    fn status_label(self) -> &'static str {
        match self {
            Self::Ollama => "Ollama local",
            Self::OpenCode => "OpenCode Go",
        }
    }
}

#[derive(Clone, Copy, Debug)]
pub enum OutputStyle {
    Chat,
    Executive,
    Bullets,
}

impl OutputStyle {
    pub fn label(self, language_code: &str) -> &'static str {
        let lang = language_code.to_lowercase();
        match self {
            Self::Chat if lang.starts_with("pt") => "Chat pronto para colar",
            Self::Executive if lang.starts_with("pt") => "Resumo executivo",
            Self::Bullets if lang.starts_with("pt") => "Bullets diretos",
            Self::Chat if lang.starts_with("fr") => "Chat prêt à coller",
            Self::Executive if lang.starts_with("fr") => "Résumé exécutif",
            Self::Bullets if lang.starts_with("fr") => "Points directs",
            Self::Chat if lang.starts_with("de") => "Chat zum Einfügen",
            Self::Executive if lang.starts_with("de") => "Management-Zusammenfassung",
            Self::Bullets if lang.starts_with("de") => "Direkte Stichpunkte",
            Self::Chat if lang.starts_with("ja") => "貼り付け用チャット",
            Self::Executive if lang.starts_with("ja") => "エグゼクティブ要約",
            Self::Bullets if lang.starts_with("ja") => "箇条書き",
            Self::Chat if lang.starts_with("zh") => "可直接粘贴的聊天文本",
            Self::Executive if lang.starts_with("zh") => "执行摘要",
            Self::Bullets if lang.starts_with("zh") => "精简要点",
            Self::Chat if lang.starts_with("ru") => "Текст для чата",
            Self::Executive if lang.starts_with("ru") => "Краткое резюме",
            Self::Bullets if lang.starts_with("ru") => "Короткие пункты",
            Self::Chat if lang.starts_with("ar") => "نص جاهز للدردشة",
            Self::Executive if lang.starts_with("ar") => "ملخص تنفيذي",
            Self::Bullets if lang.starts_with("ar") => "نقاط مباشرة",
            Self::Chat if lang.starts_with("hi") => "चैट में चिपकाने के लिए पाठ",
            Self::Executive if lang.starts_with("hi") => "कार्यकारी सारांश",
            Self::Bullets if lang.starts_with("hi") => "सीधे बुलेट पॉइंट्स",
            Self::Chat if lang.starts_with("en") => "Ready-to-paste chat",
            Self::Executive if lang.starts_with("en") => "Executive summary",
            Self::Bullets if lang.starts_with("en") => "Direct bullets",
            Self::Chat => "Chat listo para pegar",
            Self::Executive => "Resumen ejecutivo",
            Self::Bullets => "Bullets directos",
        }
    }

    pub(crate) fn chat_instruction(self) -> &'static str {
        match self {
            Self::Chat => {
                "'chat_text' debe ser un mensaje llamativo, corto y listo para copiar y pegar en un chat. Debe usar iconos/emojis, un gancho estilo clickbait PERO fiel al contenido, incluir la URL, un mini resumen potente y puntos importantes. No inventes nada."
            }
            Self::Executive => {
                "'chat_text' debe ser un texto ejecutivo y sobrio, listo para compartir con un equipo o jefatura. Debe incluir URL, contexto breve, resumen ejecutivo y puntos clave."
            }
            Self::Bullets => {
                "'chat_text' debe ser ultra directo, listo para pegar en chat, casi todo en bullets cortos, incluyendo URL y conclusiones accionables."
            }
        }
    }
}

#[derive(Clone, Debug)]
pub struct AiSummary {
    pub summary: String,
    pub key_points: Vec<String>,
    pub chat_text: String,
    pub status: String,
}

#[derive(Clone)]
pub struct SummaryService {
    client: reqwest::Client,
    model: String,
    endpoint: String,
    max_chars: usize,
    chunk_size: usize,
    max_chunks: usize,
    provider: AiProvider,
    models_url: String,
    api_token: Option<String>,
    session_id: String,
}

impl fmt::Debug for SummaryService {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SummaryService")
            .field("provider", &self.provider)
            .field("model", &self.model)
            .field("endpoint", &self.endpoint)
            .field("models_url", &self.models_url)
            .field("api_token", &self.api_token.as_ref().map(|_| "<redacted>"))
            .field("session_id", &self.session_id)
            .field("max_chars", &self.max_chars)
            .field("chunk_size", &self.chunk_size)
            .field("max_chunks", &self.max_chunks)
            .finish_non_exhaustive()
    }
}

impl SummaryService {
    /// Environment-only base service. The app layer resolves the active provider
    /// (persisted > `AI_PROVIDER` > Ollama) in `resolve_ai_settings`, so this
    /// reader exists for the environment-precedence tests only.
    #[cfg(test)]
    pub fn from_env() -> Self {
        Self::from_lookup(|key| std::env::var(key).ok())
    }

    /// Environment defaults for an explicit provider, ignoring `AI_PROVIDER`.
    /// The app layer uses this when the UI switches provider and for the
    /// configuration-error fallback, which must never follow the environment
    /// provider instead of the one selected in the app.
    pub fn from_env_for(provider: AiProvider) -> Self {
        Self::build(provider, &|key| std::env::var(key).ok())
    }

    #[cfg(test)]
    fn from_lookup(lookup: impl Fn(&str) -> Option<String>) -> Self {
        let provider = resolve_provider(lookup("AI_PROVIDER").as_deref());
        Self::build(provider, &lookup)
    }

    fn build(provider: AiProvider, lookup: &impl Fn(&str) -> Option<String>) -> Self {
        let client = reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(600))
            .build()
            .expect("no se pudo crear cliente HTTP");

        let max_chars = lookup("MAX_TRANSCRIPT_CHARS_FOR_AI")
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(400_000);
        // `AI_*` is the provider-neutral name; the `OLLAMA_*` names are kept as
        // aliases so existing environments keep working.
        let chunk_size = lookup("AI_CHUNK_SIZE")
            .or_else(|| lookup("OLLAMA_CHUNK_SIZE"))
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(max_chars);
        let max_chunks = lookup("AI_MAX_CHUNKS")
            .or_else(|| lookup("OLLAMA_MAX_CHUNKS"))
            .and_then(|value| value.parse::<usize>().ok())
            .unwrap_or(6);

        let ollama_endpoint = lookup("OLLAMA_CHAT_URL").unwrap_or_else(|| {
            let host = lookup("OLLAMA_HOST").unwrap_or_else(|| "127.0.0.1".into());
            let port = lookup("OLLAMA_PORT").unwrap_or_else(|| "11434".into());
            let scheme = if host.starts_with("http://") || host.starts_with("https://") {
                ""
            } else {
                "http://"
            };
            format!("{scheme}{host}:{port}/api/chat")
        });

        let (endpoint, model, models_url) = match provider {
            AiProvider::Ollama => (
                ollama_endpoint.clone(),
                lookup("OLLAMA_MODEL").unwrap_or_default(),
                ollama_tags_url(&ollama_endpoint),
            ),
            AiProvider::OpenCode => (
                lookup("OPENCODE_CHAT_URL")
                    .unwrap_or_else(|| OPENCODE_DEFAULT_CHAT_URL.to_string()),
                lookup("OPENCODE_MODEL").unwrap_or_default(),
                lookup("OPENCODE_MODELS_URL")
                    .unwrap_or_else(|| OPENCODE_DEFAULT_MODELS_URL.to_string()),
            ),
        };

        let api_token = lookup("OPENCODE_API_KEY")
            .map(|token| token.trim().to_string())
            .filter(|token| !token.is_empty());

        Self {
            client,
            model,
            endpoint,
            max_chars,
            chunk_size,
            max_chunks,
            provider,
            models_url,
            api_token,
            session_id: process_session_id(),
        }
    }

    pub fn model_name(&self) -> &str {
        &self.model
    }

    pub fn endpoint(&self) -> &str {
        &self.endpoint
    }

    pub fn provider(&self) -> AiProvider {
        self.provider
    }

    #[cfg(test)]
    pub fn chunk_size(&self) -> usize {
        self.chunk_size
    }

    #[cfg(test)]
    pub fn max_chunks(&self) -> usize {
        self.max_chunks
    }

    pub fn models_url(&self) -> &str {
        &self.models_url
    }

    pub fn session_id(&self) -> &str {
        &self.session_id
    }

    pub fn with_model(&self, model: impl Into<String>) -> Self {
        let mut cloned = self.clone();
        cloned.model = model.into();
        cloned
    }

    /// Replace the chat endpoint. For Ollama the derived `/api/tags` URL stays in sync.
    pub fn with_endpoint(&self, endpoint: impl Into<String>) -> Self {
        let mut cloned = self.clone();
        cloned.endpoint = endpoint.into();
        if cloned.provider == AiProvider::Ollama {
            cloned.models_url = ollama_tags_url(&cloned.endpoint);
        }
        cloned
    }

    /// Switch backend. The caller is responsible for supplying the matching
    /// endpoint, `models_url` and model through the other builders.
    pub fn with_provider(&self, provider: AiProvider) -> Self {
        let mut cloned = self.clone();
        cloned.provider = provider;
        cloned
    }

    pub fn with_models_url(&self, models_url: impl Into<String>) -> Self {
        let mut cloned = self.clone();
        cloned.models_url = models_url.into();
        cloned
    }

    /// Set the API token. Blank input clears it.
    pub fn with_api_token(&self, api_token: impl Into<String>) -> Self {
        let mut cloned = self.clone();
        let token = api_token.into();
        let token = token.trim();
        cloned.api_token = (!token.is_empty()).then(|| token.to_string());
        cloned
    }

    /// Whether an API token is configured. The token itself is never exposed.
    pub fn has_api_token(&self) -> bool {
        self.api_token
            .as_ref()
            .is_some_and(|token| !token.is_empty())
    }

    pub async fn list_models(&self) -> Result<Vec<String>, SummaryError> {
        let models_url = resolve_models_url(self.provider(), self.endpoint(), self.models_url());

        let response = self
            .apply_provider_headers(self.client.get(models_url))
            .send()
            .await?
            .error_for_status()?;
        let body = response.text().await?;

        parse_models_body(self.provider(), &body)
    }

    /// OpenCode Go rejects unauthenticated requests, so stop before spending a
    /// round trip and tell the user what is actually missing.
    fn missing_credentials_error(&self, response_language: &str) -> Option<SummaryError> {
        if self.provider == AiProvider::OpenCode && !self.has_api_token() {
            let message = if response_language.starts_with("en") {
                "OpenCode Go requires an API key: paste it in the provider API key field or export OPENCODE_API_KEY"
            } else {
                "OpenCode Go requiere una API key: pegala en el campo API key del proveedor o exportá OPENCODE_API_KEY"
            };
            return Some(SummaryError::InvalidResponse(message.to_string()));
        }
        None
    }

    fn apply_provider_headers(&self, request: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        request_headers(
            self.provider(),
            self.session_id(),
            self.api_token.as_deref(),
        )
        .into_iter()
        .fold(request, |request, (name, value)| {
            request.header(name, value)
        })
    }

    pub async fn summarize(
        &self,
        transcript: &TranscriptBundle,
        output_style: OutputStyle,
        response_language: &str,
    ) -> Result<AiSummary, SummaryError> {
        info!(
            "ai summarize start: model={} lang={} transcript_chars={}",
            self.model,
            response_language,
            transcript.full_text.chars().count()
        );
        if let Some(error) = self.missing_credentials_error(response_language) {
            return Ok(self.local_fallback(
                transcript,
                output_style,
                Some(error.user_message()),
                response_language,
            ));
        }

        let cleaned = clean_transcript(&transcript.full_text);
        let limited = limit_chars(&cleaned, self.max_chars);
        let (chunks, truncated) =
            split_into_chunks_reporting(&limited, self.chunk_size, self.max_chunks);
        if truncated {
            warn!(
                "ai summarize {} recortó el transcript: {} bloques de {} chars cubren solo una parte (subí AI_MAX_CHUNKS o AI_CHUNK_SIZE)",
                self.provider.as_str(),
                chunks.len(),
                self.chunk_size
            );
        }

        match self
            .summarize_with_provider(transcript, &chunks, output_style, response_language)
            .await
        {
            Ok(mut summary) => {
                info!(
                    "ai summarize {} ok: model={} chunks={} summary_chars={}",
                    self.provider.as_str(),
                    self.model,
                    chunks.len(),
                    summary.summary.chars().count()
                );
                summary.status = summary_status(
                    self.provider(),
                    &self.model,
                    chunks.len(),
                    truncated,
                    response_language,
                );
                Ok(summary)
            }
            Err(error) => {
                warn!(
                    "ai summarize {} failed -> fallback: model={} error={}",
                    self.provider.as_str(),
                    self.model,
                    error
                );
                Ok(self.local_fallback(
                    transcript,
                    output_style,
                    Some(error.user_message()),
                    response_language,
                ))
            }
        }
    }

    pub async fn ask_about_video(
        &self,
        source_url: &str,
        transcript_text: &str,
        current_share_text: &str,
        user_prompt: &str,
        replace_share_text: bool,
        response_language: &str,
    ) -> Result<String, SummaryError> {
        if let Some(error) = self.missing_credentials_error(response_language) {
            return Err(error);
        }

        let cleaned = clean_transcript(transcript_text);
        let context = limit_chars(&cleaned, 30_000);
        let prompt = if replace_share_text {
            format!(
                "Tienes contexto de un video de YouTube.\n\
                URL: {source_url}\n\n\
                Texto listo para pegar actual:\n{current_share_text}\n\n\
                Transcripción útil:\n{context}\n\n\
                Tarea:\n{user_prompt}\n\n\
                Devuelve SOLO el nuevo texto final mejorado, sin comillas, sin explicación extra. \
                Mantén los hechos fieles al contenido y conserva la URL final. \
                Responde en el idioma {response_language}."
            )
        } else {
            format!(
                "Responde usando SOLO el contexto del video de YouTube cuando sea relevante.\n\
                URL: {source_url}\n\n\
                Texto listo para pegar actual:\n{current_share_text}\n\n\
                Transcripción útil:\n{context}\n\n\
                Pregunta/instrucción del usuario:\n{user_prompt}\n\n\
                Responde en el idioma {response_language}, claro y directo. Si propones mejoras, no inventes datos."
            )
        };

        self.run_text_prompt(&prompt).await
    }

    async fn summarize_with_provider(
        &self,
        transcript: &TranscriptBundle,
        chunks: &[String],
        output_style: OutputStyle,
        response_language: &str,
    ) -> Result<AiSummary, SummaryError> {
        if chunks.is_empty() {
            return Err(SummaryError::InvalidResponse(
                "No hay contenido utilizable para resumir".into(),
            ));
        }

        let final_json = if chunks.len() == 1 {
            let prompt = build_final_prompt(
                &transcript.source_url,
                &chunks[0],
                output_style,
                response_language,
            );
            self.run_json_prompt(&prompt).await?
        } else {
            let mut partials = Vec::new();
            for (idx, chunk) in chunks.iter().enumerate() {
                let prompt = build_chunk_prompt(
                    idx + 1,
                    chunks.len(),
                    chunk,
                    output_style,
                    response_language,
                );
                let part = self.run_json_prompt(&prompt).await?;
                partials.push(part);
            }

            let combined_prompt = build_combine_prompt(
                &transcript.source_url,
                &partials,
                output_style,
                response_language,
            );
            self.run_json_prompt(&combined_prompt).await?
        };

        let summary = normalize_text(&final_json.summary);
        let key_points = dedup_items(final_json.key_points)
            .into_iter()
            .map(|point| normalize_text(&point))
            .filter(|point| point.len() > 10)
            .take(8)
            .collect::<Vec<_>>();
        let chat_text = if final_json.chat_text.trim().is_empty() {
            build_chat_text(
                &transcript.source_url,
                &summary,
                &key_points,
                output_style,
                response_language,
            )
        } else {
            normalize_text(&final_json.chat_text)
        };

        if summary.is_empty() {
            return Err(SummaryError::InvalidResponse(format!(
                "{} devolvió JSON sin summary",
                self.provider.short_name()
            )));
        }

        Ok(AiSummary {
            summary,
            key_points,
            chat_text,
            status: String::new(),
        })
    }

    async fn run_json_prompt(&self, prompt: &str) -> Result<AiSummaryJson, SummaryError> {
        let payload = build_chat_payload(self.provider, &self.model, prompt, true);

        let res = self.post_with_retry(&payload).await?;
        let body = res.text().await?;
        let content = extract_content(self.provider, &body)?;

        if content.is_empty() {
            return Err(SummaryError::EmptyResponse);
        }

        parse_model_json(&content, self.provider)
    }

    async fn run_text_prompt(&self, prompt: &str) -> Result<String, SummaryError> {
        let payload = build_chat_payload(self.provider, &self.model, prompt, false);

        let res = self.post_with_retry(&payload).await?;
        let body = res.text().await?;
        let content = extract_content(self.provider, &body)?;

        if content.is_empty() {
            return Err(SummaryError::EmptyResponse);
        }

        Ok(content)
    }

    async fn post_with_retry(
        &self,
        payload: &serde_json::Value,
    ) -> Result<reqwest::Response, SummaryError> {
        let mut last_error: Option<SummaryError> = None;
        for attempt in 0..3 {
            let response = self
                .apply_provider_headers(self.client.post(&self.endpoint))
                .json(payload)
                .send()
                .await;
            let failure = match response {
                Ok(response) => match response.error_for_status_ref() {
                    Ok(_) => return Ok(response),
                    Err(error) => {
                        // The gateway explains the reason in the body (for example
                        // "OpenCode Go requires an API key"); keep it in the log.
                        let snippet = response
                            .text()
                            .await
                            .unwrap_or_default()
                            .chars()
                            .take(300)
                            .collect::<String>();
                        warn!(
                            "ai request rejected: provider={} status={} url={} body={}",
                            self.provider.as_str(),
                            error.status().map(|status| status.as_u16()).unwrap_or(0),
                            self.endpoint(),
                            snippet.trim()
                        );
                        SummaryError::from(error)
                    }
                },
                Err(error) => SummaryError::from(error),
            };

            let retryable = failure.is_retryable();
            last_error = Some(failure);
            if retryable && attempt < 2 {
                sleep(Duration::from_millis(400 * (attempt + 1) as u64)).await;
                continue;
            }
            break;
        }
        Err(last_error.unwrap_or_else(|| {
            SummaryError::InvalidResponse(format!(
                "No se pudo obtener respuesta de {}",
                self.provider.short_name()
            ))
        }))
    }

    fn local_fallback(
        &self,
        transcript: &TranscriptBundle,
        output_style: OutputStyle,
        error: Option<String>,
        response_language: &str,
    ) -> AiSummary {
        let cleaned = clean_transcript(&transcript.full_text);
        let limited = limit_chars(&cleaned, self.max_chars);
        let sentences = select_relevant_sentences(&limited, 5);

        let summary = if sentences.is_empty() {
            if response_language.starts_with("en") {
                "Automatic summary could not be generated.".to_string()
            } else {
                "No se pudo generar un resumen automático.".to_string()
            }
        } else {
            sentences.join(" ")
        };

        let key_points = if sentences.is_empty() {
            vec![]
        } else {
            sentences.into_iter().map(|s| s.to_string()).collect()
        };

        let chat_text = build_chat_text(
            &transcript.source_url,
            &summary,
            &key_points,
            output_style,
            response_language,
        );

        AiSummary {
            summary,
            key_points,
            chat_text,
            status: error
                .map(|e| format!("Error en IA: {}. Usando fallback extractivo.", e))
                .unwrap_or_else(|| {
                    if response_language.starts_with("en") {
                        "Using extractive fallback.".to_string()
                    } else {
                        "Usando fallback extractivo.".to_string()
                    }
                }),
        }
    }
}

fn parse_model_json(raw: &str, provider: AiProvider) -> Result<AiSummaryJson, SummaryError> {
    if let Ok(parsed) = serde_json::from_str::<AiSummaryJson>(raw) {
        return Ok(parsed);
    }

    let without_fences = raw
        .replace("```json", "")
        .replace("```JSON", "")
        .replace("```", "")
        .trim()
        .to_string();

    if let Ok(parsed) = serde_json::from_str::<AiSummaryJson>(&without_fences) {
        return Ok(parsed);
    }

    if let Some(snippet) = extract_json_object(&without_fences)
        && let Ok(parsed) = serde_json::from_str::<AiSummaryJson>(&snippet)
    {
        return Ok(parsed);
    }

    Err(SummaryError::InvalidResponse(format!(
        "Error parseando JSON de {}: {}",
        provider.short_name(),
        raw.chars().take(180).collect::<String>()
    )))
}

/// Build the chat-completions payload for the selected provider.
fn build_chat_payload(
    provider: AiProvider,
    model: &str,
    prompt: &str,
    json_mode: bool,
) -> serde_json::Value {
    let mut payload = serde_json::json!({
        "model": model,
        "messages": [
            {
                "role": "user",
                "content": prompt
            }
        ],
        "stream": false
    });

    if json_mode {
        match provider {
            AiProvider::Ollama => {
                payload["format"] = serde_json::Value::String("json".to_string());
            }
            AiProvider::OpenCode => {
                payload["response_format"] = serde_json::json!({ "type": "json_object" });
            }
        }
    }

    payload
}

/// Headers required by each provider. Ollama keeps today's (empty) header set.
fn request_headers(
    provider: AiProvider,
    session_id: &str,
    api_token: Option<&str>,
) -> Vec<(String, String)> {
    if provider != AiProvider::OpenCode {
        return Vec::new();
    }

    let mut headers = Vec::with_capacity(3);
    if let Some(token) = api_token
        .map(str::trim)
        .filter(|token| is_header_safe(token))
    {
        headers.push(("Authorization".to_string(), format!("Bearer {token}")));
    }
    headers.push(("x-opencode-session".to_string(), session_id.to_string()));
    headers.push(("User-Agent".to_string(), user_agent()));
    headers
}

fn is_header_safe(value: &str) -> bool {
    !value.is_empty() && value.chars().all(|c| c.is_ascii_graphic())
}

fn user_agent() -> String {
    format!("cliptube-ai/{}", env!("CARGO_PKG_VERSION"))
}

const SESSION_ID_PREFIX: &str = "ses_";

/// One stable session id per process, as required by the OpenCode Go docs.
fn process_session_id() -> String {
    static SESSION_ID: OnceLock<String> = OnceLock::new();
    SESSION_ID.get_or_init(new_session_id).clone()
}

fn new_session_id() -> String {
    let mut bytes = [0u8; 16];
    if getrandom::fill(&mut bytes).is_err() {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|duration| duration.as_nanos() as u64)
            .unwrap_or_default();
        let pid = u64::from(std::process::id());
        bytes[..8].copy_from_slice(&nanos.to_le_bytes());
        bytes[8..].copy_from_slice(&pid.to_le_bytes());
    }

    let mut id = String::with_capacity(SESSION_ID_PREFIX.len() + 32);
    id.push_str(SESSION_ID_PREFIX);
    for byte in bytes {
        id.push_str(&format!("{byte:02x}"));
    }
    id
}

#[cfg(test)]
fn resolve_provider(raw: Option<&str>) -> AiProvider {
    raw.and_then(AiProvider::from_str).unwrap_or_default()
}

/// Status line shown after a successful AI summary.
fn summary_status(
    provider: AiProvider,
    model: &str,
    chunks: usize,
    truncated: bool,
    response_language: &str,
) -> String {
    let english = response_language.starts_with("en");
    let mut status = match (chunks > 1, english) {
        (true, false) => format!(
            "Resumen IA generado con {} ({}) usando {} bloques del transcript limpio.",
            provider.status_label(),
            model,
            chunks
        ),
        (true, true) => format!(
            "AI summary generated with {} ({}) using {} chunks of the cleaned transcript.",
            provider.status_label(),
            model,
            chunks
        ),
        (false, false) => format!(
            "Resumen IA generado con {} ({}).",
            provider.status_label(),
            model
        ),
        (false, true) => format!(
            "AI summary generated with {} ({}).",
            provider.status_label(),
            model
        ),
    };

    if truncated {
        status.push_str(if english {
            " The transcript was truncated: the rest did not fit in the configured chunks."
        } else {
            " El transcript se recortó: el resto no entró en los bloques configurados."
        });
    }

    status
}

/// Derive the Ollama `/api/tags` URL from its chat endpoint.
fn ollama_tags_url(endpoint: &str) -> String {
    if endpoint.ends_with("/api/chat") {
        endpoint.replace("/api/chat", "/api/tags")
    } else {
        format!("{}/api/tags", endpoint.trim_end_matches('/'))
    }
}

fn resolve_models_url(provider: AiProvider, endpoint: &str, models_url: &str) -> String {
    match provider {
        AiProvider::Ollama => ollama_tags_url(endpoint),
        AiProvider::OpenCode => models_url.to_string(),
    }
}

fn parse_models_body(provider: AiProvider, body: &str) -> Result<Vec<String>, SummaryError> {
    let mut names = match provider {
        AiProvider::Ollama => parse_ollama_tags(body)?,
        AiProvider::OpenCode => parse_openai_models(body)?,
    };
    names.sort();
    names.dedup();
    Ok(names)
}

fn parse_ollama_tags(body: &str) -> Result<Vec<String>, SummaryError> {
    let tags: OllamaTagsResponse = serde_json::from_str(body)?;
    Ok(tags
        .models
        .into_iter()
        .map(|model| model.name)
        .filter(|name| !name.trim().is_empty())
        .collect())
}

fn parse_openai_models(body: &str) -> Result<Vec<String>, SummaryError> {
    let models: OpenCodeModelsResponse = serde_json::from_str(body)?;
    Ok(models
        .data
        .into_iter()
        .map(|model| model.id)
        .filter(|id| !id.trim().is_empty())
        .collect())
}

fn extract_content(provider: AiProvider, body: &str) -> Result<String, SummaryError> {
    let content = match provider {
        AiProvider::Ollama => {
            let response: OllamaChatResponse = serde_json::from_str(body)?;
            response.message.content
        }
        AiProvider::OpenCode => {
            let response: OpenCodeChatResponse = serde_json::from_str(body)?;
            response
                .choices
                .into_iter()
                .next()
                .map(|choice| choice.message.content)
                .unwrap_or_default()
        }
    };

    Ok(content.trim().to_string())
}

fn extract_json_object(raw: &str) -> Option<String> {
    let start = raw.find('{')?;
    let end = raw.rfind('}')?;
    (end > start).then(|| raw[start..=end].to_string())
}

#[derive(Clone, Debug, Deserialize)]
struct AiSummaryJson {
    summary: String,
    #[serde(default)]
    key_points: Vec<String>,
    #[serde(default)]
    chat_text: String,
}

#[derive(Debug, Deserialize)]
struct OllamaChatResponse {
    message: OllamaMessage,
}

#[derive(Debug, Deserialize)]
struct OllamaMessage {
    content: String,
}

#[derive(Debug, Deserialize)]
struct OpenCodeChatResponse {
    #[serde(default)]
    choices: Vec<OpenCodeChoice>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeChoice {
    message: OpenCodeMessage,
}

#[derive(Debug, Deserialize)]
struct OpenCodeMessage {
    #[serde(default)]
    content: String,
}

#[derive(Debug, Deserialize)]
struct OllamaTagsResponse {
    #[serde(default)]
    models: Vec<OllamaModelTag>,
}

#[derive(Debug, Deserialize)]
struct OllamaModelTag {
    name: String,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelsResponse {
    #[serde(default)]
    data: Vec<OpenCodeModelEntry>,
}

#[derive(Debug, Deserialize)]
struct OpenCodeModelEntry {
    #[serde(default)]
    id: String,
}

#[derive(Debug, Error)]
pub enum SummaryError {
    #[error("La respuesta de la IA vino vacía")]
    EmptyResponse,
    #[error("La respuesta de la IA no tiene el formato esperado: {0}")]
    InvalidResponse(String),
    #[error(transparent)]
    Http(#[from] reqwest::Error),
    #[error(transparent)]
    Json(#[from] serde_json::Error),
}

impl SummaryError {
    /// Text shown to the user. Authentication failures get a concrete hint
    /// instead of a bare HTTP status, because that is the most common setup miss.
    pub fn user_message(&self) -> String {
        if let SummaryError::Http(err) = self
            && let Some(status) = err.status()
            && matches!(status.as_u16(), 401 | 403)
        {
            return format!(
                "API key inválida o ausente ({status}): revisá el campo API key del proveedor o exportá OPENCODE_API_KEY"
            );
        }
        self.to_string()
    }

    pub fn is_retryable(&self) -> bool {
        match self {
            SummaryError::Http(err) => {
                err.is_timeout()
                    || err.is_connect()
                    || err
                        .status()
                        .is_some_and(|status| status.is_server_error() || status.as_u16() == 429)
            }
            SummaryError::EmptyResponse => true,
            SummaryError::InvalidResponse(_) | SummaryError::Json(_) => false,
        }
    }

    pub fn is_fatal_for_batch(&self) -> bool {
        match self {
            SummaryError::Http(err) => {
                err.is_connect()
                    || err.is_timeout()
                    || err.status().is_some_and(|status| {
                        status.as_u16() == 401
                            || status.as_u16() == 403
                            || status.as_u16() == 404
                            || status.as_u16() == 429
                            || status.as_u16() == 503
                    })
            }
            _ => false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::{Read, Write};
    use std::net::TcpListener;

    /// Create a `SummaryError::Http` with the given HTTP status code
    /// by making a real HTTP request to a local TCP server.
    fn http_err_with_status(status: u16) -> SummaryError {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();

        let handle = std::thread::spawn(move || {
            let (mut stream, _) = listener.accept().unwrap();
            let mut buf = [0; 4096];
            let _ = stream.read(&mut buf);
            let response =
                format!("HTTP/1.1 {status} Test\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            let _ = stream.write_all(response.as_bytes());
        });

        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = rt.block_on(async {
            let client = reqwest::Client::builder().no_proxy().build().unwrap();
            let resp = client
                .get(format!("http://127.0.0.1:{port}"))
                .send()
                .await
                .unwrap();
            resp.error_for_status().unwrap_err()
        });

        handle.join().unwrap();
        SummaryError::Http(err)
    }

    #[test]
    fn test_429_is_fatal_for_batch() {
        let err = http_err_with_status(429);
        assert!(
            err.is_fatal_for_batch(),
            "429 should be fatal for batch after retries exhausted"
        );
    }

    #[test]
    fn test_400_is_not_fatal_for_batch() {
        let err = http_err_with_status(400);
        assert!(
            !err.is_fatal_for_batch(),
            "400 should not be fatal for batch"
        );
    }

    #[test]
    fn test_401_is_fatal_for_batch() {
        let err = http_err_with_status(401);
        assert!(err.is_fatal_for_batch(), "401 should be fatal for batch");
    }

    #[test]
    fn test_503_is_fatal_for_batch() {
        let err = http_err_with_status(503);
        assert!(err.is_fatal_for_batch(), "503 should be fatal for batch");
    }

    #[test]
    fn test_empty_response_not_fatal() {
        let err = SummaryError::EmptyResponse;
        assert!(
            !err.is_fatal_for_batch(),
            "EmptyResponse should not be fatal for batch"
        );
    }

    #[test]
    fn ai_provider_round_trips_and_rejects_unknown_values() {
        for provider in AiProvider::ALL {
            assert_eq!(AiProvider::from_str(provider.as_str()), Some(provider));
        }
        assert_eq!(
            AiProvider::from_str("  OpenCode  "),
            Some(AiProvider::OpenCode)
        );
        assert_eq!(AiProvider::from_str("OLLAMA"), Some(AiProvider::Ollama));
        assert_eq!(AiProvider::from_str("gpt-4"), None);
        assert_eq!(AiProvider::from_str(""), None);
        assert_eq!(AiProvider::default(), AiProvider::Ollama);
        assert_eq!(resolve_provider(None), AiProvider::Ollama);
        assert_eq!(resolve_provider(Some("opencode")), AiProvider::OpenCode);
        assert_eq!(resolve_provider(Some("nope")), AiProvider::Ollama);
    }

    #[test]
    fn json_payload_uses_provider_wire_format() {
        let ollama = build_chat_payload(AiProvider::Ollama, "llama3", "hola", true);
        assert_eq!(
            ollama,
            serde_json::json!({
                "model": "llama3",
                "messages": [{"role": "user", "content": "hola"}],
                "stream": false,
                "format": "json"
            })
        );
        assert!(ollama.get("response_format").is_none());

        let opencode = build_chat_payload(AiProvider::OpenCode, "go-model", "hola", true);
        assert_eq!(
            opencode,
            serde_json::json!({
                "model": "go-model",
                "messages": [{"role": "user", "content": "hola"}],
                "stream": false,
                "response_format": {"type": "json_object"}
            })
        );
        assert!(opencode.get("format").is_none());
    }

    #[test]
    fn text_payload_has_no_json_format_for_either_provider() {
        let expected = serde_json::json!({
            "model": "m",
            "messages": [{"role": "user", "content": "p"}],
            "stream": false
        });
        assert_eq!(
            build_chat_payload(AiProvider::Ollama, "m", "p", false),
            expected
        );
        assert_eq!(
            build_chat_payload(AiProvider::OpenCode, "m", "p", false),
            expected
        );
    }

    #[test]
    fn opencode_headers_carry_auth_session_and_user_agent() {
        let headers = request_headers(AiProvider::OpenCode, "ses_abc", Some("oc_sk_test"));
        let map = headers
            .into_iter()
            .collect::<std::collections::HashMap<_, _>>();
        assert_eq!(
            map.get("Authorization").map(String::as_str),
            Some("Bearer oc_sk_test")
        );
        assert_eq!(
            map.get("x-opencode-session").map(String::as_str),
            Some("ses_abc")
        );
        let user_agent = map.get("User-Agent").map(String::as_str).unwrap_or("");
        assert_eq!(
            user_agent,
            format!("cliptube-ai/{}", env!("CARGO_PKG_VERSION"))
        );
    }

    #[test]
    fn opencode_headers_skip_absent_or_unusable_tokens() {
        for token in [None, Some(""), Some("   "), Some("with space")] {
            let map = request_headers(AiProvider::OpenCode, "ses_abc", token)
                .into_iter()
                .collect::<std::collections::HashMap<_, _>>();
            assert!(
                !map.contains_key("Authorization"),
                "token {token:?} must not produce an Authorization header"
            );
            assert!(map.contains_key("x-opencode-session"));
            assert!(map.contains_key("User-Agent"));
        }
    }

    #[test]
    fn ollama_headers_stay_empty() {
        assert!(
            request_headers(AiProvider::Ollama, "ses_abc", Some("oc_sk_test")).is_empty(),
            "ollama requests must not gain Authorization or x-opencode-session headers"
        );
    }

    #[test]
    fn models_url_follows_provider() {
        assert_eq!(
            resolve_models_url(
                AiProvider::Ollama,
                "http://127.0.0.1:11434/api/chat",
                "ignored"
            ),
            "http://127.0.0.1:11434/api/tags"
        );
        assert_eq!(
            resolve_models_url(AiProvider::Ollama, "http://host:1234/", "ignored"),
            "http://host:1234/api/tags"
        );
        assert_eq!(
            resolve_models_url(
                AiProvider::OpenCode,
                "https://opencode.ai/inference/go/openai/v1/chat/completions",
                "https://example.test/v1/models"
            ),
            "https://example.test/v1/models"
        );
    }

    #[test]
    fn models_body_parsing_sorts_dedups_and_tolerates_empty_data() {
        let openai = r#"{"data":[{"id":"b"},{"id":"a"},{"id":"b"},{}]}"#;
        assert_eq!(
            parse_models_body(AiProvider::OpenCode, openai).unwrap(),
            vec!["a".to_string(), "b".to_string()]
        );
        assert_eq!(
            parse_models_body(AiProvider::OpenCode, r#"{"object":"list"}"#).unwrap(),
            Vec::<String>::new()
        );
        let ollama = r#"{"models":[{"name":"z"},{"name":"y"},{"name":"z"},{"name":" "}]}"#;
        assert_eq!(
            parse_models_body(AiProvider::Ollama, ollama).unwrap(),
            vec!["y".to_string(), "z".to_string()]
        );
    }

    #[test]
    fn response_content_is_read_from_provider_envelope() {
        assert_eq!(
            extract_content(AiProvider::Ollama, r#"{"message":{"content":" hola "}}"#).unwrap(),
            "hola"
        );
        assert_eq!(
            extract_content(
                AiProvider::OpenCode,
                r#"{"choices":[{"message":{"content":" hola "}}]}"#
            )
            .unwrap(),
            "hola"
        );
        assert_eq!(
            extract_content(AiProvider::OpenCode, r#"{"choices":[]}"#).unwrap(),
            ""
        );
    }

    #[test]
    fn from_lookup_keeps_legacy_ollama_defaults() {
        let service = SummaryService::from_lookup(|_| None);
        assert_eq!(service.provider(), AiProvider::Ollama);
        assert_eq!(service.endpoint(), "http://127.0.0.1:11434/api/chat");
        assert_eq!(service.models_url(), "http://127.0.0.1:11434/api/tags");
        assert_eq!(service.model_name(), "");
        assert!(!service.has_api_token());
    }

    #[test]
    fn from_lookup_reads_opencode_settings() {
        let env = std::collections::HashMap::from([
            ("AI_PROVIDER", "opencode"),
            ("OPENCODE_MODEL", "go-model"),
            ("OPENCODE_API_KEY", "  oc_sk_test  "),
        ]);
        let service =
            SummaryService::from_lookup(|key| env.get(key).map(|value| value.to_string()));
        assert_eq!(service.provider(), AiProvider::OpenCode);
        assert_eq!(service.endpoint(), OPENCODE_DEFAULT_CHAT_URL);
        assert_eq!(service.models_url(), OPENCODE_DEFAULT_MODELS_URL);
        assert_eq!(service.model_name(), "go-model");
        assert!(service.has_api_token());
        assert!(!service.session_id().is_empty());
    }

    #[test]
    fn status_and_credential_messages_follow_the_response_language() {
        let english = summary_status(AiProvider::OpenCode, "go-model", 2, true, "en");
        assert!(english.starts_with("AI summary generated with OpenCode Go"));
        assert!(english.contains("was truncated"));

        let service = SummaryService::from_lookup(|_| None).with_provider(AiProvider::OpenCode);
        let error = service
            .missing_credentials_error("en")
            .expect("opencode without a key must be rejected");
        assert!(error.user_message().contains("requires an API key"));
    }

    #[test]
    fn truncation_is_reported_in_the_status_line() {
        let status = summary_status(AiProvider::OpenCode, "go-model", 2, true, "es");
        assert!(status.contains("OpenCode Go (go-model)"));
        assert!(
            status.contains("El transcript se recortó"),
            "unexpected status: {status}"
        );
        assert!(
            !summary_status(AiProvider::OpenCode, "go-model", 2, false, "es").contains("recortó")
        );
    }

    #[test]
    fn ai_chunk_names_win_over_the_legacy_ollama_aliases() {
        let legacy = SummaryService::from_lookup(|key| match key {
            "OLLAMA_CHUNK_SIZE" => Some("111".to_string()),
            "OLLAMA_MAX_CHUNKS" => Some("2".to_string()),
            _ => None,
        });
        assert_eq!(legacy.chunk_size(), 111);
        assert_eq!(legacy.max_chunks(), 2);

        let preferred = SummaryService::from_lookup(|key| match key {
            "AI_CHUNK_SIZE" => Some("222".to_string()),
            "AI_MAX_CHUNKS" => Some("4".to_string()),
            "OLLAMA_CHUNK_SIZE" => Some("111".to_string()),
            "OLLAMA_MAX_CHUNKS" => Some("2".to_string()),
            _ => None,
        });
        assert_eq!(preferred.chunk_size(), 222);
        assert_eq!(preferred.max_chunks(), 4);
    }

    #[test]
    fn opencode_without_a_key_fails_before_the_request() {
        let without_key = SummaryService::from_lookup(|_| None)
            .with_provider(AiProvider::OpenCode)
            .with_model("go-model");
        let error = without_key
            .missing_credentials_error("es")
            .expect("opencode without a key must be rejected locally");
        assert!(error.user_message().contains("requiere una API key"));

        let with_key = without_key.with_api_token("oc_sk_probe");
        assert!(with_key.missing_credentials_error("es").is_none());

        let ollama = SummaryService::from_lookup(|_| None);
        assert!(ollama.missing_credentials_error("es").is_none());
    }

    #[test]
    fn authentication_errors_get_a_concrete_hint() {
        let unauthorized = http_err_with_status(401);
        let message = unauthorized.user_message();
        assert!(message.contains("API key inválida o ausente"), "{message}");
        assert!(!message.contains("HTTP status client error"));

        assert_eq!(
            SummaryError::EmptyResponse.user_message(),
            SummaryError::EmptyResponse.to_string()
        );
    }

    #[test]
    fn ollama_status_text_is_unchanged() {
        assert_eq!(
            summary_status(AiProvider::Ollama, "llama3", 1, false, "es"),
            "Resumen IA generado con Ollama local (llama3)."
        );
        assert_eq!(
            summary_status(AiProvider::Ollama, "llama3", 3, false, "es"),
            "Resumen IA generado con Ollama local (llama3) usando 3 bloques del transcript limpio."
        );
        assert_eq!(
            summary_status(AiProvider::OpenCode, "go-model", 1, false, "es"),
            "Resumen IA generado con OpenCode Go (go-model)."
        );
    }

    #[test]
    fn from_env_for_builds_the_requested_provider() {
        let opencode = SummaryService::from_env_for(AiProvider::OpenCode);
        assert_eq!(opencode.provider(), AiProvider::OpenCode);
        assert!(
            opencode
                .endpoint()
                .starts_with("https://opencode.ai/inference/go")
        );
        assert!(opencode.models_url().ends_with("/v1/models"));

        let ollama = SummaryService::from_env_for(AiProvider::Ollama);
        assert_eq!(ollama.provider(), AiProvider::Ollama);
        assert_eq!(
            resolve_models_url(ollama.provider(), ollama.endpoint(), ollama.models_url()),
            ollama.models_url()
        );
    }

    #[test]
    fn session_id_is_stable_and_well_formed() {
        let id = process_session_id();
        assert!(id.starts_with("ses_"), "unexpected session id: {id}");
        assert_eq!(id.len(), 4 + 32, "unexpected session id: {id}");
        assert!(
            id[4..].chars().all(|c| c.is_ascii_hexdigit()),
            "unexpected session id: {id}"
        );
        assert_eq!(id, process_session_id());
    }

    #[test]
    fn with_endpoint_keeps_ollama_models_url_in_sync() {
        let service =
            SummaryService::from_lookup(|_| None).with_endpoint("http://192.168.1.5:1111/api/chat");
        assert_eq!(service.models_url(), "http://192.168.1.5:1111/api/tags");
        assert_eq!(
            resolve_models_url(service.provider(), service.endpoint(), service.models_url()),
            "http://192.168.1.5:1111/api/tags"
        );
    }

    #[test]
    fn with_api_token_trims_and_clears() {
        let base = SummaryService::from_lookup(|_| None).with_provider(AiProvider::OpenCode);
        let with_token = base.with_api_token("  oc_sk_test  ");
        assert!(with_token.has_api_token());
        assert!(!base.with_api_token("   ").has_api_token());
        assert!(!base.with_api_token("").has_api_token());
    }

    #[test]
    fn debug_output_redacts_api_token() {
        let service = SummaryService::from_lookup(|_| None)
            .with_provider(AiProvider::OpenCode)
            .with_api_token("oc_sk_secret_value");
        let debug = format!("{service:?}");
        assert!(
            !debug.contains("oc_sk_secret_value"),
            "api token leaked into Debug: {debug}"
        );
        assert!(debug.contains("redacted"), "Debug output: {debug}");
    }

    #[test]
    fn test_from_env_model_fallback_and_override() {
        // Sequential test: env var manipulation is not thread-safe,
        // so we test both cases in a single test function.
        let prev = std::env::var("OLLAMA_MODEL").ok();

        // 1. Unset → fallback to empty
        unsafe { std::env::remove_var("OLLAMA_MODEL") };
        let svc = SummaryService::from_env();
        assert!(
            svc.model_name().is_empty(),
            "Model should be empty when OLLAMA_MODEL is unset"
        );

        // 2. Set → reads env var
        unsafe { std::env::set_var("OLLAMA_MODEL", "test-model-v2") };
        let svc = SummaryService::from_env();
        assert_eq!(
            svc.model_name(),
            "test-model-v2",
            "Model should read from OLLAMA_MODEL env var"
        );

        // Restore original value
        if let Some(val) = prev {
            unsafe { std::env::set_var("OLLAMA_MODEL", val) };
        } else {
            unsafe { std::env::remove_var("OLLAMA_MODEL") };
        }
    }

    #[test]
    fn header_safety_rejects_crlf_and_non_graphic_tokens() {
        for token in [
            "oc_sk_ok\r\nX-Injected: 1",
            "oc_sk_ok\nX-Injected: 1",
            "oc_sk_ok\rX-Injected: 1",
            "oc_sk\tok",
            "oc_sk ok",
            "clé",
        ] {
            let headers = request_headers(AiProvider::OpenCode, "ses_abc", Some(token));
            assert!(
                headers.iter().all(|(name, _)| name != "Authorization"),
                "token {token:?} produced an Authorization header"
            );
            assert!(
                headers.iter().all(|(_, value)| !value.contains("Injected")),
                "token {token:?} injected a header"
            );
        }

        // Surrounding whitespace is trimmed into a valid value, never pasted raw.
        for token in ["oc_sk_ok\r", "  oc_sk_ok\n", "\toc_sk_ok  "] {
            let headers = request_headers(AiProvider::OpenCode, "ses_abc", Some(token));
            assert!(
                headers
                    .iter()
                    .any(|(name, value)| name == "Authorization" && value == "Bearer oc_sk_ok"),
                "token {token:?} should be trimmed into a valid bearer header"
            );
        }

        let headers = request_headers(AiProvider::OpenCode, "ses_abc", Some("oc_sk_AbC-123_xyz"));
        assert!(headers.contains(&(
            "Authorization".to_string(),
            "Bearer oc_sk_AbC-123_xyz".to_string()
        )));
    }

    #[test]
    fn token_never_reaches_debug_status_or_error_text() {
        let service = SummaryService::from_lookup(|_| None)
            .with_provider(AiProvider::OpenCode)
            .with_model("go-model")
            .with_api_token("oc_sk_probe_secret");

        let debug = format!("{service:?}");
        assert!(
            !debug.contains("oc_sk_probe_secret"),
            "leak in Debug: {debug}"
        );

        let status = summary_status(service.provider(), service.model_name(), 2, false, "es");
        assert!(
            !status.contains("oc_sk_probe_secret"),
            "leak in status: {status}"
        );
        assert!(
            !SummaryError::EmptyResponse
                .to_string()
                .contains("oc_sk_probe_secret")
        );

        assert!(service.has_api_token());
        assert_eq!(service.session_id().len(), 36);
        assert!(service.session_id().starts_with("ses_"));
    }

    #[test]
    fn opencode_requests_attach_the_documented_headers() {
        let service = SummaryService::from_lookup(|_| None)
            .with_provider(AiProvider::OpenCode)
            .with_endpoint(OPENCODE_DEFAULT_CHAT_URL)
            .with_model("go-model")
            .with_api_token("oc_sk_probe");
        let payload = build_chat_payload(AiProvider::OpenCode, "go-model", "hola", true);

        let request = service
            .apply_provider_headers(service.client.post(service.endpoint()))
            .json(&payload)
            .build()
            .expect("request should build");

        assert_eq!(
            request
                .headers()
                .get("authorization")
                .and_then(|value| value.to_str().ok()),
            Some("Bearer oc_sk_probe")
        );
        assert_eq!(
            request
                .headers()
                .get("x-opencode-session")
                .and_then(|value| value.to_str().ok()),
            Some(service.session_id())
        );
        assert_eq!(
            request
                .headers()
                .get("user-agent")
                .and_then(|value| value.to_str().ok()),
            Some(format!("cliptube-ai/{}", env!("CARGO_PKG_VERSION")).as_str())
        );
        assert_eq!(request.url().as_str(), OPENCODE_DEFAULT_CHAT_URL);
        assert_eq!(payload["stream"], serde_json::json!(false));
        assert_eq!(
            payload["response_format"],
            serde_json::json!({ "type": "json_object" })
        );

        let ollama_request = SummaryService::from_lookup(|_| None)
            .apply_provider_headers(service.client.post("http://127.0.0.1:11434/api/chat"))
            .json(&build_chat_payload(
                AiProvider::Ollama,
                "llama3",
                "hola",
                true,
            ))
            .build()
            .expect("request should build");
        assert!(ollama_request.headers().get("authorization").is_none());
        assert!(ollama_request.headers().get("x-opencode-session").is_none());
        assert!(ollama_request.headers().get("user-agent").is_none());
    }

    #[test]
    fn ollama_service_holding_a_token_sends_no_gateway_headers() {
        let service = SummaryService::from_lookup(|_| None)
            .with_api_token("oc_sk_probe_secret")
            .with_provider(AiProvider::Ollama)
            .with_endpoint("http://127.0.0.1:11434/api/chat");
        assert!(service.has_api_token());

        let request = service
            .apply_provider_headers(service.client.post(service.endpoint()))
            .build()
            .expect("request should build");

        assert!(request.headers().get("authorization").is_none());
        assert!(request.headers().get("x-opencode-session").is_none());
        assert!(request.headers().get("user-agent").is_none());
        assert!(!format!("{service:?}").contains("oc_sk_probe_secret"));
    }

    #[test]
    fn opencode_models_body_tolerates_extra_fields() {
        assert_eq!(
            parse_models_body(
                AiProvider::OpenCode,
                r#"{"object":"list","data":[{"id":"m1","object":"model"},{}]}"#
            )
            .unwrap(),
            vec!["m1".to_string()]
        );
    }
}
