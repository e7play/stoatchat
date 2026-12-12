//! Instance branding + configurable links: what /app and the settings show.
//!
//! Managed by instance admins through @systembot (`/links set …`, parsed in
//! `crate::commands::parse_links`), stored as one document in `e7_settings` and
//! served publicly by `GET /e7/config`. Unset entries fall back to the defaults
//! below, so a fresh install works without any configuration.

use serde::{Deserialize, Serialize};

use crate::commands::{LinkKey, LinksCommand};
use crate::store::{Store, COL_SETTINGS};

/// Document id inside `e7_settings`.
pub const SETTINGS_ID: &str = "config";
/// Platform name when `brand` is unset.
pub const DEFAULT_BRAND_NAME: &str = "E7 Play";
/// Donation / feedback target when `operator` is unset.
pub const DEFAULT_OPERATOR: &str = "Dynamic";
/// Upstream project: always credited in the settings sidebar (AGPL).
pub const STOAT_SOURCE: &str = "https://github.com/stoatchat";

/// Stored form: every entry optional (`None` = default).
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct InstanceConfig {
    #[serde(default)]
    pub brand: Brand,
    #[serde(default)]
    pub links: Links,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Brand {
    /// Platform name shown on /app.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Who receives donations and feedback.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operator: Option<String>,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Links {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub donate: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub feedback_features: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub powered_by: Option<String>,
    /// Terms of service (login page footer, settings); hidden when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub terms: Option<String>,
    /// Privacy policy (sign-up flow, login page footer, settings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub privacy: Option<String>,
    /// Help / support page (login page footer, error messages).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub support: Option<String>,
    /// Community guidelines (create server / bot dialogs, settings).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub legal: Option<String>,
    /// Download page for the instance's own desktop build (login page panel).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub download: Option<String>,
}

/// What `GET /e7/config` returns: effective names, unset links omitted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PublicConfig {
    pub brand: PublicBrand,
    pub links: Links,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub struct PublicBrand {
    pub name: String,
    pub operator: String,
}

impl InstanceConfig {
    /// Platform name (configured or default).
    pub fn brand_name(&self) -> &str {
        self.brand.name.as_deref().unwrap_or(DEFAULT_BRAND_NAME)
    }

    /// Donation / feedback target (configured or default).
    pub fn operator(&self) -> &str {
        self.brand
            .operator
            .as_deref()
            .unwrap_or(DEFAULT_OPERATOR)
    }

    /// Where "Powered by Stoat" points (default: upstream).
    pub fn powered_by(&self) -> &str {
        self.links
            .powered_by
            .as_deref()
            .unwrap_or(STOAT_SOURCE)
    }

    pub fn public(&self) -> PublicConfig {
        PublicConfig {
            brand: PublicBrand {
                name: self.brand_name().to_string(),
                operator: self.operator().to_string(),
            },
            links: self.links.clone(),
        }
    }

    /// Set one entry (`None` clears it back to the default).
    fn set(&mut self, key: LinkKey, value: Option<String>) {
        match key {
            LinkKey::Brand => self.brand.name = value,
            LinkKey::Operator => self.brand.operator = value,
            LinkKey::Donate => self.links.donate = value,
            LinkKey::Feedback => self.links.feedback = value,
            LinkKey::FeedbackFeatures => self.links.feedback_features = value,
            LinkKey::Source => self.links.source = value,
            LinkKey::PoweredBy => self.links.powered_by = value,
            LinkKey::Terms => self.links.terms = value,
            LinkKey::Privacy => self.links.privacy = value,
            LinkKey::Support => self.links.support = value,
            LinkKey::Legal => self.links.legal = value,
            LinkKey::Download => self.links.download = value,
        }
    }

    fn get(&self, key: LinkKey) -> Option<&str> {
        match key {
            LinkKey::Brand => self.brand.name.as_deref(),
            LinkKey::Operator => self.brand.operator.as_deref(),
            LinkKey::Donate => self.links.donate.as_deref(),
            LinkKey::Feedback => self.links.feedback.as_deref(),
            LinkKey::FeedbackFeatures => self.links.feedback_features.as_deref(),
            LinkKey::Source => self.links.source.as_deref(),
            LinkKey::PoweredBy => self.links.powered_by.as_deref(),
            LinkKey::Terms => self.links.terms.as_deref(),
            LinkKey::Privacy => self.links.privacy.as_deref(),
            LinkKey::Support => self.links.support.as_deref(),
            LinkKey::Legal => self.links.legal.as_deref(),
            LinkKey::Download => self.links.download.as_deref(),
        }
    }

    /// Current values as the reply to `/links`.
    pub fn table(&self) -> String {
        let mut out = String::from("**实例品牌与链接**\n");
        out.push_str("| 键 | 含义 | 当前值 |\n");
        for key in LinkKey::ALL {
            let effective = match key {
                LinkKey::Brand => self.brand_name(),
                LinkKey::Operator => self.operator(),
                LinkKey::PoweredBy => self.powered_by(),
                _ => "",
            };
            let value = match (self.get(key), effective) {
                (Some(v), _) => v.to_string(),
                (None, "") => "—".to_string(),
                (None, d) => format!("{d}（默认）"),
            };
            out.push_str(&format!("| {} | {} | {} |\n", key.as_str(), key.label(), value));
        }
        out.push_str("\n修改：`/links set <键> <值>`，恢复默认：`/links clear <键>`。");
        out
    }
}

/// Hand the instance brand to the database crate's email templates
/// (`core/database/templates/e7/`): name, support page, source code, guidelines.
pub fn init_email_brand(config: &InstanceConfig) {
    revolt_database::util::email::set_email_brand(revolt_database::util::email::EmailBrand {
        name: config.brand_name().to_string(),
        support_url: config.links.support.clone(),
        source_url: config.links.source.clone(),
        guidelines_url: config.links.legal.clone(),
    });
}

/// Load the stored config (defaults when nothing was saved yet).
pub async fn load(store: &Store) -> Result<InstanceConfig, String> {
    Ok(store
        .get::<InstanceConfig>(COL_SETTINGS, SETTINGS_ID)
        .await?
        .unwrap_or_default())
}

/// Apply one `/links` command (admins only) and return the reply text.
pub async fn apply(
    store: &Store,
    command: &LinksCommand,
    by: &revolt_database::User,
) -> Result<String, String> {
    if !crate::commands::is_admin(&by.id) {
        return Err("这个命令只对管理员开放".into());
    }
    let mut config = load(store).await?;
    let changed = match command {
        LinksCommand::Show => None,
        LinksCommand::Set { key, value } => {
            config.set(*key, Some(value.clone()));
            Some(format!("已设置 **{}**", key.as_str()))
        }
        LinksCommand::Clear(key) => {
            config.set(*key, None);
            Some(format!("已恢复 **{}** 的默认值", key.as_str()))
        }
    };
    if changed.is_some() {
        store.put(COL_SETTINGS, SETTINGS_ID, &config).await?;
        // Emails pick up a renamed brand / new links without a restart.
        init_email_brand(&config);
    }
    let mut reply = String::new();
    if let Some(note) = changed {
        reply.push_str(&note);
        reply.push_str("。\n");
    }
    reply.push_str(&config.table());
    Ok(reply)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_apply_and_unset_links_are_omitted() {
        let fresh = InstanceConfig::default();
        assert_eq!(fresh.brand_name(), DEFAULT_BRAND_NAME);
        assert_eq!(fresh.operator(), DEFAULT_OPERATOR);
        assert_eq!(fresh.powered_by(), STOAT_SOURCE);
        let public = serde_json::to_value(fresh.public()).unwrap();
        assert_eq!(public["brand"]["name"], "E7 Play");
        assert_eq!(public["brand"]["operator"], "Dynamic");
        // unset links are not serialised at all
        assert_eq!(public["links"], serde_json::json!({}));

        let mut configured = InstanceConfig::default();
        configured.set(LinkKey::Brand, Some("E7 Play".into()));
        configured.set(LinkKey::Donate, Some("https://aod.bdao.top".into()));
        let public = serde_json::to_value(configured.public()).unwrap();
        assert_eq!(public["brand"]["name"], "E7 Play");
        assert_eq!(public["links"]["donate"], "https://aod.bdao.top");
        assert!(public["links"].get("feedback").is_none());
        assert!(configured.table().contains("aod.bdao.top"));
        assert!(configured.table().contains("E7 Play") && configured.table().contains("Dynamic（默认）"));
        configured.set(LinkKey::Donate, None);
        configured.set(LinkKey::Brand, None);
        assert_eq!(configured, InstanceConfig::default());
    }

    #[test]
    fn legal_links_round_trip_and_are_omitted_when_unset() {
        let mut config = InstanceConfig::default();
        for (key, url) in [
            (LinkKey::Terms, "https://e7.example/terms"),
            (LinkKey::Privacy, "https://e7.example/privacy"),
            (LinkKey::Support, "https://e7.example/help"),
            (LinkKey::Legal, "https://e7.example/rules"),
            (LinkKey::Download, "https://e7.example/download"),
        ] {
            config.set(key, Some(url.into()));
        }
        let public = serde_json::to_value(config.public()).unwrap();
        assert_eq!(public["links"]["terms"], "https://e7.example/terms");
        assert_eq!(public["links"]["privacy"], "https://e7.example/privacy");
        assert_eq!(public["links"]["support"], "https://e7.example/help");
        assert_eq!(public["links"]["legal"], "https://e7.example/rules");
        assert_eq!(public["links"]["download"], "https://e7.example/download");
        // stored form keeps the same key names
        let stored = serde_json::to_value(&config).unwrap();
        assert_eq!(stored["links"]["legal"], "https://e7.example/rules");
        for key in [LinkKey::Terms, LinkKey::Privacy, LinkKey::Support, LinkKey::Legal, LinkKey::Download] {
            config.set(key, None);
        }
        assert_eq!(config, InstanceConfig::default());
    }
}
