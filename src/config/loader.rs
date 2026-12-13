use std::fs;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};

use anyhow::{Context, Result, anyhow};

use super::env::{Env, parse_bool};
use super::schema::{
    ConfigFile, CsvMultiResultNaming, JsonContractVersion, OutputFormat, OutputSettings, Profile,
    Settings,
};

#[derive(Debug, Clone, Default)]
pub struct CliOverrides {
    pub config_path: Option<PathBuf>,
    pub env_file: Option<PathBuf>,
    pub profile: Option<String>,
    pub server: Option<String>,
    pub port: Option<u16>,
    pub database: Option<String>,
    pub user: Option<String>,
    pub password: Option<String>,
    pub password_env: Option<String>,
    pub timeout_ms: Option<u64>,
    pub production: bool,
    pub query_timeout: Option<NonZeroU32>,
    pub query_cost_limit: Option<u32>,
    pub encrypt: Option<bool>,
    pub trust_cert: Option<bool>,
}

#[derive(Debug, Clone)]
pub struct LoadOptions {
    pub cli: CliOverrides,
    pub cwd: PathBuf,
    pub home_dir: Option<PathBuf>,
    pub xdg_config_dir: Option<PathBuf>,
}

#[derive(Debug, Clone)]
pub struct ResolvedConfig {
    pub config_path: Option<PathBuf>,
    pub profile_name: String,
    pub connection: ConnectionSettings,
    pub settings: SettingsResolved,
    /// True when no config file, `--server` or env var named a server, so the
    /// target is the built-in `localhost:1433/master` default.
    pub uses_builtin_target: bool,
}

const DEFAULT_PROFILE: &str = "default";
const DEFAULT_PRODUCTION_QUERY_TIMEOUT: NonZeroU32 =
    NonZeroU32::new(15).expect("the default query deadline is positive");
const DEFAULT_PRODUCTION_COST_LIMIT: u32 = 2000;
const URL_ENV_KEYS: &[&str] = &["SSCLI_URL", "DATABASE_URL", "DB_URL", "SQLSERVER_URL"];
const SERVER_ENV_KEYS: &[&str] = &[
    "SQL_SERVER",
    "SQLSERVER_HOST",
    "DB_HOST",
    "MSSQL_HOST",
    "SQLCMDSERVER",
];

#[derive(Debug, Clone)]
pub struct ConnectionSettings {
    pub server: String,
    pub port: u16,
    pub database: String,
    pub user: Option<String>,
    pub password: Option<String>,
    pub password_source: PasswordSource,
    pub password_env: Option<String>,
    pub encrypt: bool,
    pub trust_cert: bool,
    pub timeout_ms: u64,
    pub production: bool,
    pub query_timeout: Option<NonZeroU32>,
    pub query_cost_limit: Option<u32>,
    pub default_schemas: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PasswordSource {
    None,
    Cli,
    Env,
    Profile,
    Url,
    Stdin,
}

impl PasswordSource {
    pub fn as_str(self) -> &'static str {
        match self {
            PasswordSource::None => "none",
            PasswordSource::Cli => "cli",
            PasswordSource::Env => "env",
            PasswordSource::Profile => "profile",
            PasswordSource::Url => "url",
            PasswordSource::Stdin => "stdin",
        }
    }
}

impl Default for ConnectionSettings {
    fn default() -> Self {
        Self {
            server: "localhost".to_string(),
            port: 1433,
            database: "master".to_string(),
            user: None,
            password: None,
            password_source: PasswordSource::None,
            password_env: None,
            encrypt: true,
            trust_cert: true,
            timeout_ms: 30_000,
            production: false,
            query_timeout: None,
            query_cost_limit: None,
            default_schemas: vec!["dbo".to_string()],
        }
    }
}

impl ConnectionSettings {
    /// Return the per-request deadline in seconds, if one applies.
    pub fn query_timeout_seconds(&self) -> Option<NonZeroU32> {
        self.query_timeout
            .or(self.production.then_some(DEFAULT_PRODUCTION_QUERY_TIMEOUT))
    }

    /// Return the session cost ceiling for production, including zero to disable it.
    pub fn query_cost_limit(&self) -> Option<u32> {
        self.production.then_some(
            self.query_cost_limit
                .unwrap_or(DEFAULT_PRODUCTION_COST_LIMIT),
        )
    }
}

#[derive(Debug, Clone)]
pub struct SettingsResolved {
    pub output: OutputSettingsResolved,
}

#[derive(Debug, Clone)]
pub struct OutputSettingsResolved {
    pub default_format: OutputFormat,
    pub json: JsonSettingsResolved,
    pub csv: CsvSettingsResolved,
}

#[derive(Debug, Clone)]
pub struct JsonSettingsResolved {
    pub contract_version: JsonContractVersion,
    pub pretty: bool,
}

#[derive(Debug, Clone)]
pub struct CsvSettingsResolved {
    pub multi_result_naming: CsvMultiResultNaming,
}

impl Default for SettingsResolved {
    fn default() -> Self {
        Self {
            output: OutputSettingsResolved {
                default_format: OutputFormat::Pretty,
                json: JsonSettingsResolved {
                    contract_version: JsonContractVersion::V1,
                    pretty: true,
                },
                csv: CsvSettingsResolved {
                    multi_result_naming: CsvMultiResultNaming::SuffixNumber,
                },
            },
        }
    }
}

pub fn load_config(options: &LoadOptions, env: &Env) -> Result<ResolvedConfig> {
    let config_path = resolve_config_path(options, env)?;
    let config_file = match &config_path {
        Some(path) => load_config_file(path)?,
        None => ConfigFile::default(),
    };

    let requested_profile =
        resolve_profile_name(options, env, config_file.default_profile.as_deref());
    let profile_name = requested_profile
        .clone()
        .unwrap_or_else(|| DEFAULT_PROFILE.to_string());
    let profile_from_cli = options.cli.profile.is_some();

    let mut connection = ConnectionSettings::default();
    let mut settings = SettingsResolved::default();

    if let Some(settings_cfg) = &config_file.settings {
        apply_settings(&mut settings, settings_cfg);
    }

    match config_file.profiles.get(&profile_name) {
        Some(profile) => apply_profile(&mut connection, &mut settings, profile, env),
        // A named profile that does not exist used to fall through to the
        // built-in localhost default, so a typo silently targeted another server.
        None if requested_profile.is_some() => {
            return Err(missing_profile_error(
                &profile_name,
                config_path.as_deref(),
                &config_file,
            ));
        }
        None => {}
    }

    // Only let ambient env vars override when the profile was NOT explicitly set via CLI.
    // This keeps the common “env > config” behavior for defaults, while making
    // `--profile` deterministic even in repos with .env files.
    if !profile_from_cli {
        apply_env_overrides(&mut connection, &mut settings, env);
        if !options.cli.production
            && let Some(value) = env.get("SQL_PRODUCTION")
        {
            connection.production |=
                parse_bool(&value).context("SQL_PRODUCTION must be a boolean")?;
        }
        if options.cli.query_cost_limit.is_none()
            && let Some(value) = env.get("SQL_QUERY_COST_LIMIT")
        {
            connection.query_cost_limit = Some(
                value
                    .parse()
                    .context("SQL_QUERY_COST_LIMIT must be a nonnegative integer")?,
            );
        }
    }
    apply_cli_overrides(&mut connection, &mut settings, &options.cli, env)?;

    let uses_builtin_target = config_path.is_none()
        && options.cli.server.is_none()
        && env.get_any(URL_ENV_KEYS).is_none()
        && env.get_any(SERVER_ENV_KEYS).is_none();

    Ok(ResolvedConfig {
        config_path,
        profile_name,
        connection,
        settings,
        uses_builtin_target,
    })
}

/// Return the profile the caller asked for, or `None` when nothing named one.
///
/// A name from `--profile`, `SQL_SERVER_PROFILE` or the config's `defaultProfile`
/// must exist; only the implicit `default` may be absent.
fn resolve_profile_name(
    options: &LoadOptions,
    env: &Env,
    default_profile: Option<&str>,
) -> Option<String> {
    options
        .cli
        .profile
        .clone()
        .or_else(|| env.get_any(&["SQL_SERVER_PROFILE", "SQLSERVER_PROFILE"]))
        .or_else(|| default_profile.map(str::to_string))
}

/// Build the error for a named profile that the config does not define.
fn missing_profile_error(
    name: &str,
    config_path: Option<&Path>,
    config_file: &ConfigFile,
) -> anyhow::Error {
    let Some(path) = config_path else {
        return anyhow!(
            "Profile '{}' requested but no config file was found. Create \
             .sql-server/config.yaml, pass --config, or connect with --server.",
            name
        );
    };
    let mut available: Vec<&str> = config_file.profiles.keys().map(String::as_str).collect();
    available.sort_unstable();
    let available = if available.is_empty() {
        "none".to_string()
    } else {
        available.join(", ")
    };
    anyhow!(
        "Profile '{}' not found in {} (available: {})",
        name,
        path.display(),
        available
    )
}

fn resolve_config_path(options: &LoadOptions, env: &Env) -> Result<Option<PathBuf>> {
    if let Some(path) = &options.cli.config_path {
        if !path.exists() {
            return Err(anyhow!("Config file not found: {}", path.display()));
        }
        return Ok(Some(path.clone()));
    }

    if let Some(path) = env.get_any(&["SQL_SERVER_CONFIG", "SQLSERVER_CONFIG"]) {
        let path = PathBuf::from(path);
        if !path.exists() {
            return Err(anyhow!("Config file not found: {}", path.display()));
        }
        return Ok(Some(path));
    }

    if let Some(path) = find_local_config(&options.cwd, options.home_dir.as_deref()) {
        return Ok(Some(path));
    }

    if let Some(path) = find_global_config(options.xdg_config_dir.as_deref()) {
        return Ok(Some(path));
    }

    Ok(None)
}

fn find_local_config(start: &Path, home: Option<&Path>) -> Option<PathBuf> {
    let candidates = [
        ".sql-server/config.yaml",
        ".sql-server/config.yml",
        ".sql-server/config.json",
        ".sqlserver/config.yaml",
        ".sqlserver/config.yml",
        ".sqlserver/config.json",
    ];

    for dir in start.ancestors() {
        for candidate in &candidates {
            let path = dir.join(candidate);
            if path.is_file() {
                return Some(path);
            }
        }

        if let Some(home_dir) = home
            && dir == home_dir
        {
            break;
        }
    }

    None
}

fn find_global_config(xdg_config: Option<&Path>) -> Option<PathBuf> {
    let base = xdg_config?;
    let candidates = [
        "sql-server/config.yaml",
        "sql-server/config.yml",
        "sql-server/config.json",
    ];

    for candidate in &candidates {
        let path = base.join(candidate);
        if path.is_file() {
            return Some(path);
        }
    }

    None
}

fn load_config_file(path: &Path) -> Result<ConfigFile> {
    let content = fs::read_to_string(path)
        .with_context(|| format!("Failed to read config file: {}", path.display()))?;

    match path.extension().and_then(|ext| ext.to_str()) {
        Some("yaml") | Some("yml") => {
            serde_yaml::from_str(&content).context("Failed to parse YAML config")
        }
        Some("json") => serde_json::from_str(&content).context("Failed to parse JSON config"),
        _ => Err(anyhow!("Unsupported config file extension")),
    }
}

fn apply_profile(
    connection: &mut ConnectionSettings,
    settings: &mut SettingsResolved,
    profile: &Profile,
    env: &Env,
) {
    if let Some(server) = &profile.server {
        connection.server = server.clone();
    }
    if let Some(port) = profile.port {
        connection.port = port;
    }
    if let Some(database) = &profile.database {
        connection.database = database.clone();
    }
    if let Some(user) = &profile.user {
        connection.user = Some(user.clone());
    }
    if let Some(password) = &profile.password {
        connection.password = Some(password.clone());
        connection.password_source = PasswordSource::Profile;
        connection.password_env = None;
    } else if let Some(env_key) = &profile.password_env {
        connection.password_env = Some(env_key.clone());
        if let Some(value) = env.get(env_key) {
            connection.password = Some(value);
            connection.password_source = PasswordSource::Env;
        }
    }
    if let Some(encrypt) = profile.encrypt {
        connection.encrypt = encrypt;
    }
    if let Some(trust_cert) = profile.trust_cert {
        connection.trust_cert = trust_cert;
    }
    if let Some(timeout) = profile.timeout {
        connection.timeout_ms = timeout;
    }
    connection.production = profile.production;
    connection.query_cost_limit = profile.query_cost_limit;
    if let Some(default_schemas) = &profile.default_schemas {
        connection.default_schemas = default_schemas.clone();
    }

    if let Some(settings_profile) = &profile.settings {
        apply_settings(settings, settings_profile);
    }
}

fn apply_settings(settings: &mut SettingsResolved, overrides: &Settings) {
    if let Some(output) = &overrides.output {
        apply_output_settings(&mut settings.output, output);
    }
}

fn apply_output_settings(settings: &mut OutputSettingsResolved, overrides: &OutputSettings) {
    if let Some(default_format) = overrides.default_format {
        settings.default_format = default_format;
    }
    if let Some(json) = &overrides.json {
        if let Some(contract_version) = json.contract_version {
            settings.json.contract_version = contract_version;
        }
        if let Some(pretty) = json.pretty {
            settings.json.pretty = pretty;
        }
    }
    if let Some(csv) = &overrides.csv
        && let Some(multi_result_naming) = csv.multi_result_naming
    {
        settings.csv.multi_result_naming = multi_result_naming;
    }
}

fn apply_env_overrides(
    connection: &mut ConnectionSettings,
    _settings: &mut SettingsResolved,
    env: &Env,
) {
    if let Some(url) = env.get_any(URL_ENV_KEYS)
        && let Ok(parsed) = parse_connection_url(&url)
    {
        if let Some(server) = parsed.server {
            connection.server = server;
        }
        if let Some(port) = parsed.port {
            connection.port = port;
        }
        if let Some(database) = parsed.database {
            connection.database = database;
        }
        if let Some(user) = parsed.user {
            connection.user = Some(user);
        }
        if let Some(password) = parsed.password {
            connection.password = Some(password);
            connection.password_source = PasswordSource::Url;
            connection.password_env = None;
        }
        if let Some(encrypt) = parsed.encrypt {
            connection.encrypt = encrypt;
        }
        if let Some(trust_cert) = parsed.trust_cert {
            connection.trust_cert = trust_cert;
        }
        if let Some(timeout_ms) = parsed.timeout_ms {
            connection.timeout_ms = timeout_ms;
        }
    }

    if let Some(server) = env.get_any(SERVER_ENV_KEYS) {
        connection.server = server;
    }
    if let Some(port) = env.get_any(&["SQL_PORT", "SQLSERVER_PORT", "DB_PORT", "MSSQL_PORT"])
        && let Ok(port) = port.parse::<u16>()
    {
        connection.port = port;
    }
    if let Some(database) = env.get_any(&[
        "SQL_DATABASE",
        "SQLSERVER_DB",
        "DATABASE",
        "DB_NAME",
        "MSSQL_DATABASE",
        "SQLCMDDBNAME",
    ]) {
        connection.database = database;
    }
    if let Some(user) = env.get_any(&[
        "SQL_USER",
        "SQLSERVER_USER",
        "DB_USER",
        "MSSQL_USER",
        "SQLCMDUSER",
    ]) {
        connection.user = Some(user);
    }
    if let Some((password_key, password)) = env.get_any_with_key(&[
        "SQL_PASSWORD",
        "SA_PASSWORD",
        "MSSQL_SA_PASSWORD",
        "SQLSERVER_PASSWORD",
        "DB_PASSWORD",
        "MSSQL_PASSWORD",
        "SQLCMDPASSWORD",
    ]) {
        connection.password = Some(password);
        connection.password_source = PasswordSource::Env;
        connection.password_env = Some(password_key);
    }
    if let Some(encrypt) = env.get("SQL_ENCRYPT").and_then(|v| parse_bool(&v)) {
        connection.encrypt = encrypt;
    }
    if let Some(trust_cert) = env
        .get("SQL_TRUST_SERVER_CERTIFICATE")
        .and_then(|v| parse_bool(&v))
    {
        connection.trust_cert = trust_cert;
    }
    if let Some(timeout) = env.get_any(&["SQL_CONNECT_TIMEOUT", "DB_CONNECT_TIMEOUT"])
        && let Ok(timeout) = timeout.parse::<u64>()
    {
        connection.timeout_ms = timeout;
    }
}

fn apply_cli_overrides(
    connection: &mut ConnectionSettings,
    _settings: &mut SettingsResolved,
    cli: &CliOverrides,
    env: &Env,
) -> Result<()> {
    if let Some(server) = &cli.server {
        connection.server = server.clone();
    }
    if let Some(port) = cli.port {
        connection.port = port;
    }
    if let Some(database) = &cli.database {
        connection.database = database.clone();
    }
    if let Some(user) = &cli.user {
        connection.user = Some(user.clone());
    }
    if let Some(password) = &cli.password {
        connection.password = Some(password.clone());
        connection.password_source = PasswordSource::Cli;
        connection.password_env = None;
    }
    if let Some(env_key) = &cli.password_env {
        connection.password_env = Some(env_key.clone());
        let value = env
            .get(env_key)
            .ok_or_else(|| anyhow!("Password env var not set: {}", env_key))?;
        connection.password = Some(value);
        connection.password_source = PasswordSource::Env;
    }
    if let Some(timeout_ms) = cli.timeout_ms {
        connection.timeout_ms = timeout_ms;
    }
    connection.production |= cli.production;
    connection.query_timeout = cli.query_timeout;
    if let Some(limit) = cli.query_cost_limit {
        connection.query_cost_limit = Some(limit);
    }
    if let Some(encrypt) = cli.encrypt {
        connection.encrypt = encrypt;
    }
    if let Some(trust_cert) = cli.trust_cert {
        connection.trust_cert = trust_cert;
    }
    Ok(())
}

#[derive(Debug, Default)]
struct ParsedUrl {
    server: Option<String>,
    port: Option<u16>,
    database: Option<String>,
    user: Option<String>,
    password: Option<String>,
    encrypt: Option<bool>,
    trust_cert: Option<bool>,
    timeout_ms: Option<u64>,
}

fn parse_connection_url(input: &str) -> Result<ParsedUrl> {
    let mut remaining = input.trim();
    if let Some(idx) = remaining.find("://") {
        remaining = &remaining[idx + 3..];
    }

    let mut auth_part = None;
    let mut host_part = remaining;
    if let Some(idx) = remaining.find('@') {
        auth_part = Some(&remaining[..idx]);
        host_part = &remaining[idx + 1..];
    }

    let mut host_port = host_part;
    let mut path_part = None;
    if let Some(idx) = host_part.find('/') {
        host_port = &host_part[..idx];
        path_part = Some(&host_part[idx + 1..]);
    }

    let mut parsed = ParsedUrl::default();

    if let Some(auth) = auth_part {
        let mut parts = auth.splitn(2, ':');
        let user = parts.next().unwrap_or("");
        if !user.is_empty() {
            parsed.user = Some(user.to_string());
        }
        if let Some(pass) = parts.next()
            && !pass.is_empty()
        {
            parsed.password = Some(pass.to_string());
        }
    }

    if !host_port.is_empty() {
        let mut parts = host_port.splitn(2, ':');
        let host = parts.next().unwrap_or("");
        if !host.is_empty() {
            parsed.server = Some(host.to_string());
        }
        if let Some(port) = parts.next()
            && let Ok(port) = port.parse::<u16>()
        {
            parsed.port = Some(port);
        }
    }

    if let Some(path) = path_part {
        let (db, query) = path.split_once('?').unwrap_or((path, ""));
        if !db.is_empty() {
            parsed.database = Some(db.to_string());
        }
        apply_url_query(query, &mut parsed);
    }

    if parsed.server.is_none() && parsed.database.is_none() && parsed.user.is_none() {
        return Err(anyhow!("Invalid connection URL"));
    }

    Ok(parsed)
}

fn apply_url_query(query: &str, parsed: &mut ParsedUrl) {
    for part in query.split('&') {
        if part.is_empty() {
            continue;
        }
        let (key, value) = part.split_once('=').unwrap_or((part, ""));
        match key.to_ascii_lowercase().as_str() {
            "encrypt" => parsed.encrypt = parse_bool(value),
            "trustservercertificate" | "trust_server_certificate" | "trust-cert" => {
                parsed.trust_cert = parse_bool(value);
            }
            "timeoutms" | "timeout_ms" | "timeout" => {
                if let Ok(timeout) = value.parse::<u64>() {
                    parsed.timeout_ms = Some(timeout);
                }
            }
            _ => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::env;
    use std::fs;

    fn temp_dir(name: &str) -> PathBuf {
        let mut dir = env::temp_dir();
        dir.push(format!("sscli-test-{}-{}", name, std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).expect("create temp dir");
        dir
    }

    #[test]
    fn parses_connection_url() {
        let parsed =
            parse_connection_url("sqlserver://user:pass@localhost:1433/db").expect("parse");
        assert_eq!(parsed.server.as_deref(), Some("localhost"));
        assert_eq!(parsed.port, Some(1433));
        assert_eq!(parsed.database.as_deref(), Some("db"));
        assert_eq!(parsed.user.as_deref(), Some("user"));
        assert_eq!(parsed.password.as_deref(), Some("pass"));
    }

    #[test]
    fn loads_config_from_cli_path() {
        let dir = temp_dir("config");
        let config_path = dir.join("config.yaml");
        fs::write(
            &config_path,
            "defaultProfile: test\nprofiles:\n  test:\n    server: example\n",
        )
        .expect("write config");

        let options = LoadOptions {
            cli: CliOverrides {
                config_path: Some(config_path.clone()),
                ..CliOverrides::default()
            },
            cwd: dir.clone(),
            home_dir: None,
            xdg_config_dir: None,
        };
        let env = Env::from_pairs(&[]);
        let resolved = load_config(&options, &env).expect("load config");
        assert_eq!(resolved.connection.server, "example");
    }

    #[test]
    fn env_overrides_config_profile() {
        let dir = temp_dir("env-override");
        let config_path = dir.join("config.yml");
        fs::write(
            &config_path,
            "defaultProfile: test\nprofiles:\n  test:\n    server: config-host\n",
        )
        .expect("write config");

        let options = LoadOptions {
            cli: CliOverrides {
                config_path: Some(config_path),
                ..CliOverrides::default()
            },
            cwd: dir,
            home_dir: None,
            xdg_config_dir: None,
        };
        let env = Env::from_pairs(&[("SQL_SERVER", "env-host")]);
        let resolved = load_config(&options, &env).expect("load config");
        assert_eq!(resolved.connection.server, "env-host");
    }

    #[test]
    fn profile_password_env_is_used() {
        let dir = temp_dir("password-env");
        let config_path = dir.join("config.yml");
        fs::write(
            &config_path,
            "defaultProfile: test\nprofiles:\n  test:\n    passwordEnv: TEST_DB_PASS\n",
        )
        .expect("write config");

        let options = LoadOptions {
            cli: CliOverrides {
                config_path: Some(config_path),
                ..CliOverrides::default()
            },
            cwd: dir,
            home_dir: None,
            xdg_config_dir: None,
        };
        let env = Env::from_pairs(&[("TEST_DB_PASS", "secret")]);
        let resolved = load_config(&options, &env).expect("load config");
        assert_eq!(resolved.connection.password.as_deref(), Some("secret"));
    }

    #[test]
    fn default_profile_used_when_missing() {
        let options = LoadOptions {
            cli: CliOverrides::default(),
            cwd: env::current_dir().expect("cwd"),
            home_dir: None,
            xdg_config_dir: None,
        };
        let env = Env::from_pairs(&[]);
        let resolved = load_config(&options, &env).expect("load config");
        assert_eq!(resolved.profile_name, "default");
    }

    #[test]
    fn query_policy_defaults_and_precedence() {
        let dir = tempfile::tempdir().expect("create config directory");
        let config_path = dir.path().join("config.yaml");
        fs::write(
            &config_path,
            "defaultProfile: dev\nprofiles:\n  dev: {}\n  guarded:\n    production: true\n    queryCostLimit: 700\n",
        )
        .expect("write config");
        let mut options = LoadOptions {
            cli: CliOverrides {
                config_path: Some(config_path),
                ..CliOverrides::default()
            },
            cwd: dir.path().to_path_buf(),
            home_dir: None,
            xdg_config_dir: None,
        };
        let empty = Env::default();
        let env = Env::from_pairs(&[("SQL_PRODUCTION", "true"), ("SQL_QUERY_COST_LIMIT", "900")]);
        let policy = |options: &LoadOptions, env: &Env| {
            let connection = load_config(options, env).expect("load config").connection;
            (
                connection.query_timeout_seconds().map(NonZeroU32::get),
                connection.query_cost_limit(),
                connection.timeout_ms,
            )
        };
        assert_eq!(policy(&options, &empty), (None, None, 30_000));
        assert_eq!(policy(&options, &env), (Some(15), Some(900), 30_000));

        options.cli.profile = Some("guarded".into());
        assert_eq!(policy(&options, &env), (Some(15), Some(700), 30_000));
        options.cli.query_cost_limit = Some(0);
        options.cli.query_timeout = NonZeroU32::new(40);
        options.cli.timeout_ms = Some(250);
        assert_eq!(policy(&options, &env), (Some(40), Some(0), 250));

        options.cli.profile = Some("dev".into());
        options.cli.query_cost_limit = None;
        assert_eq!(policy(&options, &env), (Some(40), None, 250));
        options.cli.production = true;
        assert_eq!(policy(&options, &env), (Some(40), Some(2000), 250));
    }

    #[test]
    fn production_environment_works_without_a_profile() {
        let dir = tempfile::tempdir().expect("create config directory");
        let options = LoadOptions {
            cli: CliOverrides {
                server: Some("example".into()),
                ..CliOverrides::default()
            },
            cwd: dir.path().to_path_buf(),
            home_dir: None,
            xdg_config_dir: None,
        };
        let env = Env::from_pairs(&[("SQL_PRODUCTION", "1")]);
        let resolved = load_config(&options, &env).expect("load config");
        assert_eq!(
            resolved.connection.query_timeout_seconds(),
            NonZeroU32::new(15)
        );
        assert_eq!(resolved.connection.query_cost_limit(), Some(2000));
    }
}
