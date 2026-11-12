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
    pub fn from_openai(value: &Value) -> Option<Self> {
        let name = value["filename"].as_str().map(String::from);
        let source = if let Some(data) = value["file_data"].as_str() {
            let (mime, data) = if let Some(rest) = data.strip_prefix("data:") {
                let (meta, data) = rest.split_once(',')?;
                (meta.strip_suffix(";base64")?.to_string(), data.to_string())
            } else {
                ("application/pdf".into(), data.into())
            };
            Source::Base64 { mime, data }
        } else {
            Source::Url(value["file_url"].as_str()?.into())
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
