use std::future::pending;
use std::io;
use std::num::NonZeroU32;
use std::time::Duration;

use anyhow::Result;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::config::ConnectionSettings;
use crate::db::connection::build_config;
use crate::db::executor::collect_result_sets;
use crate::db::types::ResultSet;
use crate::error::{AppError, ErrorKind};

type DriverClient = tiberius::Client<Compat<TcpStream>>;
const CANCELLATION_GRACE: Duration = Duration::from_secs(5);
const QUERY_COST_EXCEEDED: u32 = 8649;

/// One SQL Server session with per-request deadlines and signal handling.
pub struct Client {
    driver: Option<DriverClient>,
    signals: Signals,
    query_timeout: Option<NonZeroU32>,
    query_cost_limit: Option<u32>,
    request_pending: bool,
    cancellation: Option<JoinHandle<Result<(), String>>>,
}

pub(crate) enum Request<'a> {
    Batch(&'a str),
    Parameterized(tiberius::Query<'a>),
}

enum RequestStop {
    Timeout(NonZeroU32),
    Signal(&'static str),
}

impl Client {
    pub(crate) async fn execute(&mut self, request: Request<'_>) -> Result<Vec<ResultSet>> {
        let driver = self.driver.as_mut().ok_or_else(|| {
            AppError::new(
                ErrorKind::QueryCancelled,
                "SQL session closed after cancellation",
            )
        })?;
        let deadline = async {
            match self.query_timeout {
                Some(seconds) => {
                    tokio::time::sleep(Duration::from_secs(u64::from(seconds.get()))).await;
                    RequestStop::Timeout(seconds)
                }
                None => pending().await,
            }
        };
        let query = async {
            self.request_pending = true;
            let stream = match request {
                Request::Batch(sql) => driver.simple_query(sql).await?,
                Request::Parameterized(query) => query.query(driver).await?,
            };
            collect_result_sets(stream).await
        };
        let stop = tokio::select! {
            biased;
            signal = self.signals.recv() => RequestStop::Signal(signal),
            stop = deadline => stop,
            result = query => {
                self.request_pending = false;
                return result.map_err(|err: tiberius::error::Error| {
                    let mut message = err.to_string();
                    if let Some(limit) = self.query_cost_limit
                        && err.code() == Some(QUERY_COST_EXCEEDED)
                    {
                        message.push_str(&format!(
                            " The configured query cost limit is {limit}. Use \
                             --query-cost-limit <COST> to raise it for this command."
                        ));
                    }
                    AppError::new(ErrorKind::Query, message).into()
                });
            }
        };
        let message = match stop {
            RequestStop::Timeout(seconds) => format!(
                "Query timed out after {seconds}s. Use \
                 --query-timeout <SECONDS> to raise the limit for this command."
            ),
            RequestStop::Signal(signal) => format!("Query interrupted by {signal}."),
        };
        let cancellation = match self.cancel_pending().await {
            Ok(true) => " SQL Server acknowledged cancellation.".to_string(),
            Ok(false) => " No request was sent.".to_string(),
            Err(error) => format!(" SQL Server cancellation could not be confirmed: {error}"),
        };
        Err(AppError::new(ErrorKind::QueryCancelled, message + &cancellation).into())
    }

    // The request future must have been dropped so the driver is available to
    // send Attention and read its acknowledgement over the same TLS session.
    // A canceled connection is retired even if the server acknowledges it.
    pub(crate) async fn cancel_pending(&mut self) -> Result<bool, String> {
        if std::mem::take(&mut self.request_pending) {
            let mut driver = self.driver.take().expect("pending request has a driver");
            // A concurrent command can stop polling this future after its other
            // connection fails. Retain the task so that command can await it.
            self.cancellation = Some(tokio::spawn(async move {
                match timeout(CANCELLATION_GRACE, driver.cancel_query()).await {
                    Ok(Ok(())) => Ok(()),
                    Ok(Err(err)) => Err(err.to_string()),
                    Err(_) => Err(format!(
                        "no acknowledgment after {} seconds",
                        CANCELLATION_GRACE.as_secs()
                    )),
                }
            }));
        }
        let Some(task) = self.cancellation.as_mut() else {
            return Ok(false);
        };
        let result = task.await;
        self.cancellation = None;
        result.map_err(|err| err.to_string())?.map(|()| true)
    }
}

#[cfg(unix)]
struct Signals {
    interrupt: tokio::signal::unix::Signal,
    terminate: tokio::signal::unix::Signal,
    hangup: tokio::signal::unix::Signal,
}

#[cfg(unix)]
impl Signals {
    fn new() -> io::Result<Self> {
        use tokio::signal::unix::{SignalKind, signal};
        Ok(Self {
            interrupt: signal(SignalKind::interrupt())?,
            terminate: signal(SignalKind::terminate())?,
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> &'static str {
        tokio::select! {
            _ = self.interrupt.recv() => "SIGINT",
            _ = self.terminate.recv() => "SIGTERM",
            _ = self.hangup.recv() => "SIGHUP",
        }
    }
}

#[cfg(windows)]
struct Signals(tokio::signal::windows::CtrlC);

#[cfg(windows)]
impl Signals {
    fn new() -> io::Result<Self> {
        Ok(Self(tokio::signal::windows::ctrl_c()?))
    }

    async fn recv(&mut self) -> &'static str {
        self.0.recv().await;
        "Ctrl-C"
    }
}

/// Connect to SQL Server using resolved settings.
///
/// # Arguments
///
/// * `settings` - Resolved connection settings (host, auth, TLS flags, timeout).
///
/// # Returns
///
/// A session configured with the resolved query policy.
///
/// # Errors
///
/// Returns an error if DNS resolution, TCP connect, or login fails, or if the
/// configured timeout elapses during connect or login. Also returns an error
/// if signal registration or production session setup fails.
pub async fn connect(settings: &ConnectionSettings) -> Result<Client> {
    let mut signals = Signals::new()?;
    let driver = tokio::select! {
        biased;
        signal = signals.recv() => {
            return Err(AppError::new(ErrorKind::Connection, format!("Connection interrupted by {signal}.")).into());
        }
        result = connect_driver(settings) => result?,
    };
    let mut client = Client {
        driver: Some(driver),
        signals,
        query_timeout: settings.query_timeout_seconds(),
        query_cost_limit: settings.query_cost_limit(),
        request_pending: false,
        cancellation: None,
    };
    if let Some(limit) = client.query_cost_limit {
        let sql = format!("SET QUERY_GOVERNOR_COST_LIMIT {limit}");
        client.execute(Request::Batch(&sql)).await?;
    }
    Ok(client)
}

async fn connect_driver(settings: &ConnectionSettings) -> Result<DriverClient> {
    let config =
        build_config(settings).map_err(|err| AppError::new(ErrorKind::Config, err.to_string()))?;
    let timeout_duration = if settings.timeout_ms == 0 {
        None
    } else {
        Some(Duration::from_millis(settings.timeout_ms))
    };

    // `timeout` wraps the future in an outer Result for Elapsed vs IO errors.
    let tcp = if let Some(duration) = timeout_duration {
        timeout(duration, TcpStream::connect(config.get_addr()))
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorKind::Connection,
                    format!("Connection timed out after {} ms", settings.timeout_ms),
                )
            })?
            .map_err(|err| AppError::new(ErrorKind::Connection, err.to_string()))?
    } else {
        TcpStream::connect(config.get_addr())
            .await
            .map_err(|err| AppError::new(ErrorKind::Connection, err.to_string()))?
    };
    tcp.set_nodelay(true)?;
    let client = if let Some(duration) = timeout_duration {
        timeout(duration, DriverClient::connect(config, tcp.compat_write()))
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorKind::Connection,
                    format!("Login timed out after {} ms", settings.timeout_ms),
                )
            })?
            .map_err(|err| AppError::new(ErrorKind::Connection, err.to_string()))?
    } else {
        DriverClient::connect(config, tcp.compat_write())
            .await
            .map_err(|err| AppError::new(ErrorKind::Connection, err.to_string()))?
    };
    Ok(client)
}
