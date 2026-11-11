mod actions;
mod assets;
mod render;
mod render_chat;
mod render_main;
mod render_topbar;
mod use_cases;
mod view_model;

use std::{
    sync::{Arc, Mutex, RwLock},
    time::{Duration, Instant},
};

use eframe::egui;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc::{UnboundedReceiver, UnboundedSender, unbounded_channel};
use tracing::{error, info};

use crate::{
    ai::{AiProvider, SummaryService},
    db::{self, VideoEntry, open_db},
    proxy::ProxyManager,
    transcript::{TranscriptSegment, TranscriptService},
    ui::{components::install_multilingual_fonts, i18n::UiLanguage},
};

use self::{
    actions::{
        AiEnvDefaults, PersistedAiFields, ResolvedAiSettings, active_model_for,
        initial_model_options, load_persisted_settings, ollama_settings_from_endpoint,
        resolve_ai_settings,
    },
    assets::load_embedded_svg_color_image,
};

const APP_SETTINGS_KEY: &str = "cliptube_app_settings";
const COPY_FEEDBACK_DURATION: Duration = Duration::from_millis(1400);
const HISTORY_UI_LIMIT: usize = 10;
const DASHBOARD_REFRESH_INTERVAL: Duration = Duration::from_millis(1500);

#[derive(Clone)]
struct AppState {
    transcript_service: Arc<TranscriptService>,
    summary_service: Arc<SummaryService>,
    proxy_manager: Arc<RwLock<ProxyManager>>,
    /// Long-lived connection reused by the dashboard refresh cycle
    /// (never opened per tick). None when the DB is unavailable.
    background_db: Arc<Mutex<Option<rusqlite::Connection>>>,
}

/// Settings blob saved by eframe. The struct never derives `Debug` because it
/// carries the OpenCode API key in plain text.
#[derive(Clone, Default, Serialize, Deserialize)]
struct PersistedUiSettings {
    ui_language: String,
    languages: String,
    /// Ollama model; the OpenCode model lives in `opencode_model`.
    model_name: String,
    output_style_index: usize,
    ollama_host: String,
    ollama_port: String,
    ollama_endpoint_override: String,
    #[serde(default)]
    proxy_enabled: bool,
    #[serde(default)]
    proxy_url: String,
    /// Empty means "not persisted yet" and lets the environment decide.
    #[serde(default)]
    ai_provider: String,
    #[serde(default)]
    opencode_chat_url: String,
    #[serde(default)]
    opencode_models_url: String,
    #[serde(default)]
    opencode_model: String,
    #[serde(default)]
    opencode_api_key: String,
}

#[derive(Clone)]
struct ResultViewModel {
    video_id: String,
    source_url: String,
    title: Option<String>,
    channel: Option<String>,
    video_meta: String,
    summary: String,
    key_points_text: String,
    chat_text: String,
    share_text: String,
    transcript_text: String,
    transcript_char_count: usize,
    ai_status: String,
    language_label: String,
    is_generated: bool,
    subtitle_kind: String,
    output_style: String,
    output_style_index: usize,
    ui_language: String,
    model_name: String,
    ollama_endpoint: String,
    segments: Vec<TranscriptSegment>,
}

enum BackgroundMessage {
    Success(ResultViewModel),
    ChatSuccess {
        reply: String,
        replace_share_text: bool,
    },
    ModelsLoaded(Vec<String>),
    ImportProgress {
        current: usize,
        total: usize,
    },
    ImportComplete {
        new_count: usize,
        updated_count: usize,
        entries: Vec<VideoEntry>,
    },
    AutoQueueProgress {
        current: usize,
        total: usize,
        video_id: String,
    },
    AutoQueueItemComplete {
        video_id: String,
        result: ResultViewModel,
    },
    AutoQueueError {
        video_id: String,
        error: String,
        is_fatal: bool,
    },
    AutoQueueComplete,
    ReprocessSegmentsProgress {
        current: usize,
        total: usize,
        video_id: String,
    },
    ReprocessSegmentsItemComplete {
        video_id: String,
    },
    ReprocessSegmentsError {
        video_id: String,
        error: String,
        is_fatal: bool,
    },
    ReprocessSegmentsComplete {
        processed: usize,
        failed: usize,
    },
    ReprocessSummariesProgress {
        current: usize,
        total: usize,
        video_id: String,
    },
    ReprocessSummariesItemComplete {
        video_id: String,
        result: ResultViewModel,
    },
    ReprocessSummariesError {
        video_id: String,
        error: String,
        is_fatal: bool,
    },
    ReprocessSummariesComplete {
        processed: usize,
        failed: usize,
    },
    WhisperListProgress {
        current: usize,
        total: usize,
    },
    WhisperListComplete {
        total: usize,
        content: String,
    },
    DashboardCountsUpdated {
        counts: Option<DashboardCounts>,
    },
    Error(String),
    Status(String),
}

#[derive(Clone)]
struct ChatMessage {
    role: ChatRole,
    content: String,
}

#[derive(Clone, Copy)]
enum ChatRole {
    User,
    Assistant,
}

#[derive(Clone, Copy, Default)]
pub(super) struct DashboardCounts {
    pub pending: usize,
    pub retryable: usize,
    pub missing_segments: usize,
    pub retryable_with_transcript: usize,
    pub missing_transcripts: usize,
    pub transcript_errors: usize,
}

pub struct YoutubeNativeApp {
    state: AppState,
    runtime: tokio::runtime::Runtime,
    tx: UnboundedSender<BackgroundMessage>,
    rx: UnboundedReceiver<BackgroundMessage>,
    url: String,
    languages: String,
    ui_language: UiLanguage,
    ai_provider: AiProvider,
    /// Ollama model, kept from the local provider's previous configuration.
    model_name: String,
    opencode_model: String,
    opencode_chat_url: String,
    opencode_models_url: String,
    opencode_api_key: String,
    /// What startup resolved (persisted, environment or default). Persistence
    /// only writes AI values that differ from this baseline, so environment
    /// configuration is never frozen into the settings file.
    ai_baseline: ResolvedAiSettings,
    /// The AI fields the settings blob already held, so an autosave that does not
    /// touch them keeps the user's previously persisted values.
    ai_persisted: PersistedAiFields,
    model_options: Vec<String>,
    output_style_index: usize,
    busy: bool,
    status_text: String,
    source_url: String,
    video_meta: String,
    summary: String,
    key_points_text: String,
    share_text: String,
    latest_share_link: String,
    share_link_token_input: String,
    share_link_resolved_text: String,
    whisper_candidates_text: String,
    transcript_text: String,
    chat_input: String,
    ollama_host: String,
    ollama_port: String,
    ollama_endpoint_override: String,
    chat_messages: Vec<ChatMessage>,
    brand_logo: egui::TextureHandle,
    copy_feedback_started_at: Option<Instant>,
    pub(super) db_conn: Option<rusqlite::Connection>,
    pub(super) history_entries: Vec<VideoEntry>,
    pub(super) transcript_error_entries: Vec<VideoEntry>,
    pub(super) history_page: usize,
    pub(super) history_total: usize,
    pub(super) show_history_panel: bool,
    pub(super) history_import_status: String,
    pub(super) history_file_path: String,
    pub(super) importing_history: bool,
    pub(super) import_progress_current: usize,
    pub(super) import_progress_total: usize,
    pub(super) show_file_browser: bool,
    pub(super) file_browser_current_dir: std::path::PathBuf,
    pub(super) file_browser_entries: Vec<(String, bool)>,
    pub(super) proxy_enabled: bool,
    pub(super) proxy_url: String,
    pub(super) force_reanalyze: bool,
    pub(super) auto_processing: bool,
    pub(super) auto_queue: Vec<String>,
    pub(super) auto_current: usize,
    pub(super) auto_total: usize,
    pub(super) auto_status: String,
    pub(super) auto_stop_requested: bool,
    pub(super) segments: Vec<TranscriptSegment>,
    pub(super) reprocess_segments_processing: bool,
    pub(super) reprocess_segments_queue: Vec<String>,
    pub(super) reprocess_segments_current: usize,
    pub(super) reprocess_segments_total: usize,
    pub(super) reprocess_segments_status: String,
    pub(super) reprocess_segments_stop_requested: bool,
    pub(super) transcript_only_mode: bool,
    pub(super) reprocess_summaries_processing: bool,
    pub(super) reprocess_summaries_queue: Vec<String>,
    pub(super) reprocess_summaries_current: usize,
    pub(super) reprocess_summaries_total: usize,
    pub(super) reprocess_summaries_status: String,
    pub(super) reprocess_summaries_stop_requested: bool,
    pub(super) whisper_processing: bool,
    pub(super) whisper_stop_requested: bool,
    pub(super) whisper_cancel_token: std::sync::Arc<std::sync::atomic::AtomicBool>,
    pub(super) whisper_status: String,
    pub(super) whisper_current: usize,
    pub(super) whisper_total: usize,
    pub(super) dashboard_counts: DashboardCounts,
    pub(super) dashboard_last_refresh: Option<Instant>,
    pub(super) dashboard_refresh_in_flight: bool,
    pub(super) transcript_fail_no_subs: Vec<String>,
    pub(super) transcript_fail_age_restricted: Vec<String>,
    pub(super) transcript_fail_antibot: Vec<String>,
    pub(super) transcript_fail_other: Vec<String>,
}
impl YoutubeNativeApp {
    pub fn new(cc: &eframe::CreationContext<'_>) -> Self {
        install_multilingual_fonts(&cc.egui_ctx);
        let (tx, rx) = unbounded_channel();
        let persisted = cc.storage.and_then(load_persisted_settings);
        info!(
            "settings storage: available={} persisted={}",
            cc.storage.is_some(),
            persisted.is_some()
        );
        let ai_settings =
            resolve_ai_settings(persisted.as_ref(), &AiEnvDefaults::from_process_env());
        let summary_service = Arc::new(SummaryService::from_env_for(ai_settings.provider));
        let ollama_defaults = SummaryService::from_env_for(AiProvider::Ollama);
        let ui_language = persisted
            .as_ref()
            .and_then(|settings| UiLanguage::from_code(&settings.ui_language))
            .unwrap_or_else(UiLanguage::detect_system);
        let default_model = persisted
            .as_ref()
            .map(|settings| settings.model_name.clone())
            .filter(|name: &String| !name.trim().is_empty())
            .unwrap_or_else(|| ollama_defaults.model_name().to_string());
        let (default_host, default_port, default_override) =
            ollama_settings_from_endpoint(ollama_defaults.endpoint());
        let model_options = initial_model_options(
            ai_settings.provider,
            &default_model,
            &ai_settings.opencode_model,
        );

        let db_conn = match open_db() {
            Ok(conn) => {
                info!("[DB] Database opened successfully at {:?}", db::db_path());
                Some(conn)
            }
            Err(e) => {
                error!("[DB] Failed to open database: {e}");
                None
            }
        };
        let history_entries = db_conn
            .as_ref()
            .and_then(|conn| db::load_videos_limited(conn, HISTORY_UI_LIMIT).ok())
            .unwrap_or_default();
        let history_total = db_conn
            .as_ref()
            .and_then(|conn| db::count_videos(conn).ok())
            .map(|v| v as usize)
            .unwrap_or(history_entries.len());

        let persisted_proxy_url = persisted
            .as_ref()
            .map(|settings| settings.proxy_url.clone())
            .filter(|u: &String| !u.trim().is_empty())
            .unwrap_or_default();

        // Si hay URL persistida, usarla. Sino, cargar desde env.
        let proxy_manager = Arc::new(RwLock::new(ProxyManager::from_env()));
        if !persisted_proxy_url.is_empty()
            && let Ok(pm) = proxy_manager.write()
        {
            pm.set_proxy_url(&persisted_proxy_url);
        }

        let proxy_enabled = persisted
            .as_ref()
            .map(|settings| settings.proxy_enabled)
            .unwrap_or(false);
        if proxy_enabled && let Ok(pm) = proxy_manager.write() {
            pm.set_enabled(true);
        }

        let transcript_service = Arc::new(TranscriptService::new_with_proxy(Some(
            proxy_manager.clone(),
        )));

        let background_db = Arc::new(Mutex::new(open_db().ok()));

        Self {
            state: AppState {
                transcript_service,
                summary_service,
                proxy_manager,
                background_db,
            },
            runtime: tokio::runtime::Builder::new_multi_thread()
                .enable_all()
                .build()
                .expect("no se pudo crear runtime tokio"),
            tx,
            rx,
            url: String::new(),
            languages: persisted
                .as_ref()
                .map(|settings| settings.languages.clone())
                .filter(|value: &String| !value.trim().is_empty())
                .unwrap_or_else(|| ui_language.prefers_transcript_languages().into()),
            ui_language,
            ai_baseline: ai_settings.clone(),
            ai_persisted: PersistedAiFields::from_settings(persisted.as_ref()),
            ai_provider: ai_settings.provider,
            model_name: default_model,
            opencode_model: ai_settings.opencode_model,
            opencode_chat_url: ai_settings.opencode_chat_url,
            opencode_models_url: ai_settings.opencode_models_url,
            opencode_api_key: ai_settings.opencode_api_key,
            model_options,
            output_style_index: persisted
                .as_ref()
                .map(|settings| settings.output_style_index)
                .unwrap_or(0),
            busy: false,
            status_text: ui_language.text("status_init").into(),
            source_url: String::new(),
            video_meta: String::new(),
            summary: String::new(),
            key_points_text: String::new(),
            share_text: String::new(),
            latest_share_link: String::new(),
            share_link_token_input: String::new(),
            share_link_resolved_text: String::new(),
            whisper_candidates_text: String::new(),
            transcript_text: String::new(),
            chat_input: String::new(),
            ollama_host: persisted
                .as_ref()
                .map(|settings| settings.ollama_host.clone())
                .filter(|value: &String| !value.trim().is_empty())
                .unwrap_or(default_host),
            ollama_port: persisted
                .as_ref()
                .map(|settings| settings.ollama_port.clone())
                .filter(|value: &String| !value.trim().is_empty())
                .unwrap_or(default_port),
            ollama_endpoint_override: persisted
                .as_ref()
                .map(|settings| settings.ollama_endpoint_override.clone())
                .unwrap_or(default_override),
            chat_messages: vec![ChatMessage {
                role: ChatRole::Assistant,
                content: ui_language.text("chat_initial").to_string(),
            }],
            brand_logo: cc.egui_ctx.load_texture(
                "cliptube-brand-logo",
                load_embedded_svg_color_image(),
                egui::TextureOptions::LINEAR,
            ),
            copy_feedback_started_at: None,
            db_conn,
            history_entries,
            transcript_error_entries: Vec::new(),
            history_page: 0,
            history_total,
            show_history_panel: false,
            history_import_status: String::new(),
            history_file_path: String::new(),
            importing_history: false,
            import_progress_current: 0,
            import_progress_total: 0,
            show_file_browser: false,
            file_browser_current_dir: dirs::download_dir().unwrap_or_else(|| {
                std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
            }),
            file_browser_entries: Vec::new(),
            proxy_enabled,
            proxy_url: persisted_proxy_url,
            force_reanalyze: false,
            auto_processing: false,
            auto_queue: Vec::new(),
            auto_current: 0,
            auto_total: 0,
            auto_status: String::new(),
            auto_stop_requested: false,
            segments: Vec::new(),
            reprocess_segments_processing: false,
            reprocess_segments_queue: Vec::new(),
            reprocess_segments_current: 0,
            reprocess_segments_total: 0,
            reprocess_segments_status: String::new(),
            reprocess_segments_stop_requested: false,
            transcript_only_mode: false,
            reprocess_summaries_processing: false,
            reprocess_summaries_queue: Vec::new(),
            reprocess_summaries_current: 0,
            reprocess_summaries_total: 0,
            reprocess_summaries_status: String::new(),
            reprocess_summaries_stop_requested: false,
            whisper_processing: false,
            whisper_stop_requested: false,
            whisper_cancel_token: std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false)),
            whisper_status: String::new(),
            whisper_current: 0,
            whisper_total: 0,
            dashboard_counts: DashboardCounts::default(),
            dashboard_last_refresh: None,
            dashboard_refresh_in_flight: false,
            transcript_fail_no_subs: Vec::new(),
            transcript_fail_age_restricted: Vec::new(),
            transcript_fail_antibot: Vec::new(),
            transcript_fail_other: Vec::new(),
        }
        .with_initial_model_refresh()
    }

    fn with_initial_model_refresh(mut self) -> Self {
        self.refresh_history_page();
        self.refresh_models();
        self
    }

    /// Model of the active provider: Ollama and OpenCode keep separate values,
    /// so switching provider never rewrites the other provider's model.
    fn active_model(&self) -> &str {
        active_model_for(self.ai_provider, &self.model_name, &self.opencode_model)
    }

    fn active_model_mut(&mut self) -> &mut String {
        match self.ai_provider {
            AiProvider::Ollama => &mut self.model_name,
            AiProvider::OpenCode => &mut self.opencode_model,
        }
    }

    fn set_active_model(&mut self, model: impl Into<String>) {
        let model = model.into();
        match self.ai_provider {
            AiProvider::Ollama => self.model_name = model,
            AiProvider::OpenCode => self.opencode_model = model,
        }
    }

    pub(super) fn copy_feedback_progress(&self) -> Option<f32> {
        let started_at = self.copy_feedback_started_at?;
        let elapsed = started_at.elapsed();
        if elapsed >= COPY_FEEDBACK_DURATION {
            None
        } else {
            Some(elapsed.as_secs_f32() / COPY_FEEDBACK_DURATION.as_secs_f32())
        }
    }

    pub(super) fn copy_feedback_active(&self) -> bool {
        self.copy_feedback_progress().is_some()
    }
}
