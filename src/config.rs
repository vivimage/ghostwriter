use crate::device::DeviceModel;
use crate::pen::DrawingPen;
use crate::touch::TriggerCorner;
use anyhow::Result;
use figment::{
    providers::{Env, Format, Serialized, Toml},
    Figment,
};
use serde::{Deserialize, Serialize};

/// A remote MCP server whose tools the model may call (Anthropic engine only).
///
/// In `~/.ghostwriter.toml`:
///
/// ```toml
/// [[mcp_servers]]
/// name = "notes"
/// url = "https://example.com/mcp"
/// token_env = "NOTES_MCP_TOKEN"   # optional
/// tools = ["search", "read"]      # optional
/// ```
#[derive(Serialize, Deserialize, Clone, PartialEq)]
pub struct McpServer {
    /// What the server is called in requests; unique among the servers
    pub name: String,
    /// The server's public `https://` address
    pub url: String,
    /// Access token, if the server needs one
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
    /// Environment variable that holds the access token, as an alternative to `token`
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_env: Option<String>,
    /// The only tools the model is offered; all of the server's tools when left out
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<String>>,
}

// Written by hand so that a token never ends up in a log
impl std::fmt::Debug for McpServer {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("McpServer")
            .field("name", &self.name)
            .field("url", &self.url)
            .field("token", &self.token.as_ref().map(|_| "<hidden>"))
            .field("token_env", &self.token_env)
            .field("tools", &self.tools)
            .finish()
    }
}

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq)]
#[serde(default)]
pub struct Config {
    // Direct mapping to CLI args - no arbitrary grouping
    pub engine: Option<String>,
    pub engine_base_url: Option<String>,
    pub engine_api_key: Option<String>,
    pub model: String,
    pub prompt: String,
    pub no_submit: bool,
    pub no_draw: bool,
    pub no_svg: bool,
    pub no_keyboard: bool,
    pub no_draw_progress: bool,
    pub pen: String,
    pub no_select_pen: bool,
    pub no_color: bool,
    pub stream: bool,
    pub no_whole_page: bool,
    pub input_png: Option<String>,
    pub output_file: Option<String>,
    pub model_output_file: Option<String>,
    pub save_screenshot: Option<String>,
    pub save_bitmap: Option<String>,
    pub trigger_gate: Option<String>,
    pub no_loop: bool,
    pub no_trigger: bool,
    pub apply_segmentation: bool,
    pub web_search: bool,
    pub thinking: bool,
    pub thinking_tokens: u32,
    pub log_level: String,
    pub trigger_corner: String,
    // Simulation/test mode options
    pub test_mode: Option<String>,
    pub test_device_model: Option<DeviceModel>,
    pub test_touch_events_file: Option<String>,
    pub test_screenshot_dir: Option<String>,
    pub test_auto_trigger_delay: Option<u32>, // seconds
    pub test_interaction_log: Option<String>,
    // Remote MCP servers. Kept last: TOML wants plain values before arrays of tables.
    #[serde(default)]
    pub mcp_servers: Vec<McpServer>,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            engine: None,
            engine_base_url: None,
            engine_api_key: None,
            model: "claude-sonnet-4-6".to_string(),
            prompt: "general.json".to_string(),
            no_submit: false,
            no_draw: false,
            no_svg: false,
            no_keyboard: false,
            no_draw_progress: false,
            pen: "fineliner".to_string(),
            no_select_pen: false,
            no_color: false,
            stream: false,
            no_whole_page: false,
            input_png: None,
            output_file: None,
            model_output_file: None,
            save_screenshot: None,
            save_bitmap: None,
            trigger_gate: None,
            no_loop: false,
            no_trigger: false,
            apply_segmentation: false,
            web_search: false,
            thinking: false,
            thinking_tokens: 5000,
            log_level: "info".to_string(),
            trigger_corner: "UR".to_string(),
            // Simulation/test mode defaults
            test_mode: None,
            test_device_model: None,
            test_touch_events_file: None,
            test_screenshot_dir: None,
            test_auto_trigger_delay: None,
            test_interaction_log: None,
            mcp_servers: Vec::new(),
        }
    }
}

impl Config {
    /// Load configuration using figment (file -> env -> CLI precedence)
    pub fn load<T: Serialize>(args: &T) -> Result<Self> {
        Self::load_from(args, &Self::config_path()?)
    }

    /// Like `load`, but reading the TOML config from `config_path`
    pub fn load_from<T: Serialize>(args: &T, config_path: &std::path::Path) -> Result<Self> {
        let config: Self = Figment::new()
            // Start with built-in defaults
            .merge(Serialized::defaults(Config::default()))
            // Then layer in TOML config file (if it exists)
            .merge(Toml::file(config_path))
            // Then environment variables (GHOSTWRITER_MODEL, etc.)
            .merge(Env::prefixed("GHOSTWRITER_"))
            // Finally CLI arguments (highest precedence)
            .merge(Serialized::globals(args))
            .extract()
            .map_err(|e| anyhow::anyhow!("Configuration error: {}", e))?;

        // Validate the final configuration
        config.validate()?;
        Ok(config)
    }

    /// Save current configuration to TOML file
    pub fn save(&self) -> Result<()> {
        let config_path = Self::config_path()?;

        log::info!("Saving config to {:?}", config_path);
        let content = toml::to_string_pretty(self).map_err(|e| anyhow::anyhow!("Failed to serialize config: {}", e))?;

        std::fs::write(&config_path, content).map_err(|e| anyhow::anyhow!("Failed to write config file {:?}: {}", config_path, e))?;

        Ok(())
    }

    /// Get the config file path: ~/.ghostwriter.toml
    pub fn config_path() -> Result<std::path::PathBuf> {
        let home = std::env::var("HOME").map_err(|_| anyhow::anyhow!("HOME environment variable not set"))?;
        Ok(std::path::Path::new(&home).join(".ghostwriter.toml"))
    }

    /// Validate the configuration and return any errors
    pub fn validate(&self) -> Result<()> {
        // Validate trigger corner
        TriggerCorner::from_string(&self.trigger_corner)?;

        // Validate the pen to draw with
        DrawingPen::from_name(&self.pen)?;

        // Validate thinking tokens
        if self.thinking_tokens == 0 {
            return Err(anyhow::anyhow!("thinking_tokens must be greater than 0"));
        }

        // Validate the MCP servers
        for (index, server) in self.mcp_servers.iter().enumerate() {
            if server.name.trim().is_empty() {
                return Err(anyhow::anyhow!("mcp_servers: server {} has no name", index + 1));
            }
            if !server.url.starts_with("https://") {
                return Err(anyhow::anyhow!("mcp_servers: the url of '{}' must start with https://", server.name));
            }
            if server.token.is_some() && server.token_env.is_some() {
                return Err(anyhow::anyhow!("mcp_servers: '{}' has both token and token_env, keep one", server.name));
            }
            if self.mcp_servers[..index].iter().any(|earlier| earlier.name == server.name) {
                return Err(anyhow::anyhow!("mcp_servers: the name '{}' is used twice", server.name));
            }
        }

        Ok(())
    }

    /// The MCP servers as the `mcp_servers` engine option: a JSON list of
    /// `{name, url, token?, tools?}` with each token looked up.
    ///
    /// A server whose `token_env` variable is not set is left out, with a warning,
    /// since it would only refuse the connection.
    pub fn mcp_servers_option(&self) -> String {
        let servers: Vec<serde_json::Value> = self
            .mcp_servers
            .iter()
            .filter_map(|server| {
                let token = match (&server.token, &server.token_env) {
                    (Some(token), _) => Some(token.clone()),
                    (None, Some(variable)) => match std::env::var(variable) {
                        Ok(token) if !token.trim().is_empty() => Some(token.trim().to_string()),
                        _ => {
                            log::warn!("MCP server '{}' skipped: environment variable {} is not set", server.name, variable);
                            return None;
                        }
                    },
                    (None, None) => None,
                };

                let mut entry = serde_json::json!({ "name": server.name, "url": server.url });
                if let Some(token) = token {
                    entry["token"] = token.into();
                }
                if let Some(tools) = &server.tools {
                    entry["tools"] = tools.clone().into();
                }
                Some(entry)
            })
            .collect();

        serde_json::Value::from(servers).to_string()
    }

    /// Check if test mode is enabled
    pub fn is_test_mode(&self) -> bool {
        self.test_mode.is_some()
    }

    /// Whether the model is to be told that it can draw in colour: on a Paper Pro, where
    /// ghostwriter changes the pen's colour through the palette, unless that is turned off.
    pub fn draws_in_colour(&self) -> bool {
        !self.no_color && !self.no_select_pen && !self.no_draw && !self.is_test_mode() && DeviceModel::detect() == DeviceModel::RemarkablePaperPro
    }

    /// Get the test device model, or None if not in test mode
    pub fn get_test_device_model(&self) -> Option<DeviceModel> {
        self.test_device_model
    }
}
