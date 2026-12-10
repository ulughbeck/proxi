//! File content shared by client codecs. Provider-owned file IDs cannot cross providers.

use serde_json::{Value, json};

#[derive(Debug, Clone)]
pub struct Document {
    pub name: Option<String>,
    pub source: Source,
}
#[derive(Debug, Clone)]
pub enum Source {
    Base64 { mime: String, data: String },
    Url(String),
}
impl Document {
    /// Zero-copy check matching [`Self::from_openai`], so validation does not copy base64 file payloads.
    pub fn is_valid_openai(value: &Value) -> bool {
        if let Some(data) = value["file_data"].as_str() {
            if let Some(rest) = data.strip_prefix("data:") {
                rest.split_once(',').is_some_and(|(meta, payload)| {
                    meta.strip_suffix(";base64").is_some_and(|mime| !mime.is_empty()) && !payload.is_empty()
                })
            } else {
                !data.is_empty()
            }
        } else {
            value["file_url"].as_str().is_some_and(|url| !url.is_empty())
        }
    }

    /// Zero-copy check matching [`Self::from_claude`].
    pub fn is_valid_claude(value: &Value) -> bool {
        match value["source"]["type"].as_str() {
            Some("base64") => value["source"]["media_type"].is_string() && value["source"]["data"].is_string(),
            Some("url") => value["source"]["url"].is_string(),
            _ => false,
        }
    }

    pub fn from_openai(value: &Value) -> Option<Self> {
        let name = value["filename"].as_str().map(String::from);
        let source = if let Some(data) = value["file_data"].as_str() {
            let (mime, data) = if let Some(rest) = data.strip_prefix("data:") {
                let (meta, payload) = rest.split_once(',')?;
                let mime = meta.strip_suffix(";base64").filter(|mime| !mime.is_empty())?;
                if payload.is_empty() {
                    return None;
                }
                (mime.to_string(), payload.to_string())
            } else {
                if data.is_empty() {
                    return None;
                }
                ("application/pdf".into(), data.into())
            };
            Source::Base64 { mime, data }
        } else {
            let url = value["file_url"].as_str().filter(|url| !url.is_empty())?;
            Source::Url(url.into())
        };
        Some(Self { name, source })
    }
    pub fn from_claude(value: &Value) -> Option<Self> {
        let source = match value["source"]["type"].as_str()? {
            "base64" => Source::Base64 {
                mime: value["source"]["media_type"].as_str()?.into(),
                data: value["source"]["data"].as_str()?.into(),
            },
            "url" => Source::Url(value["source"]["url"].as_str()?.into()),
            _ => return None,
        };
        Some(Self { name: value["title"].as_str().map(String::from), source })
    }
    pub fn openai(&self) -> Value {
        let mut out = json!({"type":"input_file"});
        if let Some(name) = &self.name {
            out["filename"] = name.clone().into();
        }
        match &self.source {
            Source::Base64 { mime, data } => {
                // OpenAI wants a name with inline file data. Reference: CLIProxyAPI codex_claude_request.go.
                if self.name.is_none() {
                    out["filename"] = if mime == "application/pdf" { "document.pdf" } else { "document" }.into();
                }
                out["file_data"] = format!("data:{mime};base64,{data}").into()
            }
            Source::Url(url) => out["file_url"] = url.clone().into(),
        }
        out
    }
    pub fn claude(&self) -> Value {
        let source = match &self.source {
            Source::Base64 { mime, data } => json!({"type":"base64","media_type":mime,"data":data}),
            Source::Url(url) => json!({"type":"url","url":url}),
        };
        let mut out = json!({"type":"document","source":source});
        if let Some(name) = &self.name {
            out["title"] = name.clone().into();
        }
        out
    }
}
