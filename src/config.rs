use std::env;

pub fn validate_startup_config() -> Result<(), String> {
    if let Ok(url) = env::var("OLLAMA_CHAT_URL")
        && !url.trim().is_empty()
    {
        validate_http_url("OLLAMA_CHAT_URL", &url)?;
    } else {
        let host = env::var("OLLAMA_HOST").unwrap_or_else(|_| "127.0.0.1".to_string());
        if host.trim().is_empty() {
            return Err("OLLAMA_HOST no puede estar vacío".to_string());
        }

        let port_raw = env::var("OLLAMA_PORT").unwrap_or_else(|_| "11434".to_string());
        let port = port_raw
            .trim()
            .parse::<u16>()
            .map_err(|_| "OLLAMA_PORT debe ser un número válido entre 1 y 65535".to_string())?;
        if port == 0 {
            return Err("OLLAMA_PORT debe ser mayor a 0".to_string());
        }
    }

    parse_positive_usize_env("MAX_TRANSCRIPT_CHARS_FOR_AI")?;
    parse_positive_usize_env("AI_CHUNK_SIZE")?;
    parse_positive_usize_env("AI_MAX_CHUNKS")?;
    parse_positive_usize_env("OLLAMA_CHUNK_SIZE")?;
    parse_positive_usize_env("OLLAMA_MAX_CHUNKS")?;

    validate_ai_provider_config()?;

    validate_proxy_config()?;

    Ok(())
}

fn validate_ai_provider_config() -> Result<(), String> {
    validate_ai_provider_settings(
        env::var("AI_PROVIDER").ok().as_deref(),
        env::var("OPENCODE_CHAT_URL").ok().as_deref(),
        env::var("OPENCODE_MODELS_URL").ok().as_deref(),
    )
}

fn validate_ai_provider_settings(
    provider: Option<&str>,
    opencode_chat_url: Option<&str>,
    opencode_models_url: Option<&str>,
) -> Result<(), String> {
    if let Some(raw) = provider
        && !raw.trim().is_empty()
        && crate::ai::AiProvider::from_str(raw).is_none()
    {
        return Err(format!(
            "AI_PROVIDER debe ser \"ollama\" u \"opencode\" (actual: {raw})"
        ));
    }

    for (var_name, value) in [
        ("OPENCODE_CHAT_URL", opencode_chat_url),
        ("OPENCODE_MODELS_URL", opencode_models_url),
    ] {
        if let Some(value) = value
            && !value.trim().is_empty()
        {
            validate_http_url(var_name, value)?;
        }
    }

    Ok(())
}

fn validate_proxy_config() -> Result<(), String> {
    if let Ok(raw) = env::var("YOUTUBE_PROXY_LIST") {
        let raw = raw.trim().to_string();
        if !raw.is_empty() {
            let urls: Vec<String> = serde_json::from_str(&raw)
                .map_err(|e| format!("YOUTUBE_PROXY_LIST no es un JSON array válido: {e}"))?;
            for (i, url) in urls.iter().enumerate() {
                validate_proxy_url(&format!("YOUTUBE_PROXY_LIST[{i}]"), url)?;
            }
        }
    }

    if let Ok(url) = env::var("HTTP_PROXY") {
        let url = url.trim().to_string();
        if !url.is_empty() {
            validate_proxy_url("HTTP_PROXY", &url)?;
        }
    }

    if let Ok(url) = env::var("HTTPS_PROXY") {
        let url = url.trim().to_string();
        if !url.is_empty() {
            validate_proxy_url("HTTPS_PROXY", &url)?;
        }
    }

    Ok(())
}

fn validate_proxy_url(var_name: &str, value: &str) -> Result<(), String> {
    let valid_schemes = ["http://", "https://", "socks5://", "socks5h://"];
    let has_valid_scheme = valid_schemes.iter().any(|s| value.starts_with(s));
    if !has_valid_scheme {
        return Err(format!(
            "{var_name} debe empezar con http://, https://, socks5:// o socks5h:// (actual: {value})"
        ));
    }

    let parsed =
        url::Url::parse(value).map_err(|_| format!("{var_name} no es una URL válida: {value}"))?;

    if parsed.host().is_none() {
        return Err(format!("{var_name} debe tener un host: {value}"));
    }

    if parsed.port().is_none() {
        return Err(format!("{var_name} debe tener un puerto: {value}"));
    }

    Ok(())
}

fn validate_http_url(var_name: &str, value: &str) -> Result<(), String> {
    let parsed = url::Url::parse(value.trim())
        .map_err(|_| format!("{var_name} no es una URL válida: {value}"))?;
    let scheme = parsed.scheme();
    if scheme != "http" && scheme != "https" {
        return Err(format!(
            "{var_name} debe usar http:// o https:// (actual: {scheme})"
        ));
    }
    Ok(())
}

fn parse_positive_usize_env(var_name: &str) -> Result<(), String> {
    let Ok(raw) = env::var(var_name) else {
        return Ok(());
    };
    let value = raw
        .trim()
        .parse::<usize>()
        .map_err(|_| format!("{var_name} debe ser un número entero positivo"))?;
    if value == 0 {
        return Err(format!("{var_name} debe ser mayor a 0"));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ai_provider_accepts_supported_values() {
        assert!(validate_ai_provider_settings(None, None, None).is_ok());
        assert!(validate_ai_provider_settings(Some("ollama"), None, None).is_ok());
        assert!(validate_ai_provider_settings(Some("OpenCode"), None, None).is_ok());
        assert!(validate_ai_provider_settings(Some("  opencode  "), None, None).is_ok());
        assert!(validate_ai_provider_settings(Some("   "), None, None).is_ok());
    }

    #[test]
    fn ai_provider_rejects_unknown_values() {
        let error = validate_ai_provider_settings(Some("gpt-4"), None, None).unwrap_err();
        assert!(
            error.contains("AI_PROVIDER") && error.contains("gpt-4"),
            "unexpected error: {error}"
        );
        assert!(error.contains("ollama") && error.contains("opencode"));
    }

    #[test]
    fn opencode_urls_are_validated_when_set() {
        assert!(
            validate_ai_provider_settings(
                None,
                Some("https://opencode.ai/inference/go/openai/v1/chat/completions"),
                Some("https://opencode.ai/inference/go/v1/models")
            )
            .is_ok()
        );
        assert!(validate_ai_provider_settings(None, Some(""), Some("  ")).is_ok());

        let error =
            validate_ai_provider_settings(None, Some("ftp://example.test/chat"), None).unwrap_err();
        assert!(
            error.contains("OPENCODE_CHAT_URL") && error.contains("http://"),
            "unexpected error: {error}"
        );

        let error = validate_ai_provider_settings(None, None, Some("not a url")).unwrap_err();
        assert!(
            error.contains("OPENCODE_MODELS_URL"),
            "unexpected error: {error}"
        );
    }
}
