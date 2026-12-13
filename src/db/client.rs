use std::future::pending;
use std::num::NonZeroU32;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use anyhow::Result;
use tokio::net::TcpStream;
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_util::compat::{Compat, TokioAsyncWriteCompatExt};

use crate::config::ConnectionSettings;
use crate::db::connection::build_config;
use crate::db::executor::collect_result_sets;
use crate::db::signals::{ActiveRequest, Signals};
use crate::db::transport::FlushTracked;
use crate::db::types::ResultSet;
use crate::error::{AppError, ErrorKind};

type DriverClient = tiberius::Client<Compat<FlushTracked<TcpStream>>>;
const CANCELLATION_GRACE: Duration = Duration::from_secs(5);
const QUERY_COST_EXCEEDED: u32 = 8649;

/// One SQL Server session with per-request deadlines and signal handling.
pub struct Client {
    driver: Option<DriverClient>,
    signals: Signals,
    query_timeout: Option<NonZeroU32>,
    query_cost_limit: Option<u32>,
    flushed: Arc<AtomicBool>,
    request_pending: Option<ActiveRequest>,
    cancellation: Option<JoinHandle<Cancellation>>,
}

pub(crate) enum Request<'a> {
    Batch(&'a str),
    Parameterized(tiberius::Query<'a>),
}

enum RequestStop {
    Timeout(NonZeroU32),
    Signal(&'static str),
    ReadError(tiberius::error::Error),
}

pub(crate) enum Cancellation {
    NoRequest,
    Acknowledged,
    Sent,
    SendFailed,
}

impl Cancellation {
    fn message(&self) -> &'static str {
        match self {
            Self::NoRequest => "No request was sent.",
            Self::Acknowledged => "SQL Server acknowledged cancellation.",
            Self::Sent => "Cancellation sent to SQL Server. The acknowledgment could not be read.",
            Self::SendFailed => {
                "Could not send cancellation to SQL Server. The query may still be running."
            }
        }
    }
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
            self.request_pending = Some(ActiveRequest::new());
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
            result = query => match result {
                Ok(sets) => {
                    self.request_pending = None;
                    return Ok(sets);
                }
                Err(err @ tiberius::error::Error::Server(_)) => {
                    // The driver surfaces normal SQL errors after consuming
                    // the response. A decode or I/O error can end it earlier.
                    self.request_pending = None;
                    if let Some(limit) = self.query_cost_limit
                        && err.code() == Some(QUERY_COST_EXCEEDED)
                    {
                        return Err(AppError::new(ErrorKind::Query, format!(
                            "{err} The configured query cost limit is {limit}. Use \
                             --query-cost-limit <COST> to raise it for this command."
                        )).into());
                    }
                    return Err(AppError::new(ErrorKind::Query, err.to_string()).into());
                }
                Err(err) => RequestStop::ReadError(err),
            },
        };
        let message = match stop {
            RequestStop::Timeout(seconds) => format!(
                "Query timed out after {seconds}s. Use \
                 --query-timeout <SECONDS> to raise the limit for this command."
            ),
            RequestStop::Signal(signal) => format!("Query interrupted by {signal}."),
            RequestStop::ReadError(err) => format!("Could not read the SQL response: {err}."),
        };
        let cancellation = self.cancel_pending().await;
        Err(AppError::new(
            ErrorKind::QueryCancelled,
            format!("{message} {}", cancellation.message()),
        )
        .into())
    }

    // The request future must have been dropped so the driver is available to
    // send Attention and read its acknowledgement over the same TLS session.
    // A canceled connection is retired even if the server acknowledges it.
    pub(crate) async fn cancel_pending(&mut self) -> Cancellation {
        if let Some(active) = self.request_pending.take() {
            let mut driver = self.driver.take().expect("pending request has a driver");
            let flushed = Arc::clone(&self.flushed);
            // A concurrent command can stop polling this future after its other
            // connection fails. Retain the task so that command can await it.
            self.cancellation = Some(tokio::spawn(async move {
                let _active = active;
                flushed.store(false, Ordering::Relaxed);
                match timeout(CANCELLATION_GRACE, driver.cancel_query()).await {
                    Ok(Ok(())) => return Cancellation::Acknowledged,
                    Ok(Err(err)) => tracing::debug!("SQL Server cancellation: {err}"),
                    Err(err) => tracing::debug!("SQL Server cancellation: {err}"),
                }
                if flushed.load(Ordering::Relaxed) {
                    Cancellation::Sent
                } else {
                    Cancellation::SendFailed
                }
            }));
        }
        let Some(task) = self.cancellation.as_mut() else {
            return Cancellation::NoRequest;
        };
        let result = task.await;
        self.cancellation = None;
        result.unwrap_or_else(|err| {
            tracing::debug!("SQL Server cancellation task: {err}");
            Cancellation::SendFailed
        })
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
    let signals = Signals::new()?;
    let flushed = Arc::new(AtomicBool::new(false));
    let driver = connect_driver(settings, Arc::clone(&flushed)).await?;
    let mut client = Client {
        driver: Some(driver),
        signals,
        query_timeout: settings.query_timeout_seconds(),
        query_cost_limit: settings.query_cost_limit(),
        flushed,
        request_pending: None,
        cancellation: None,
    };
    if let Some(limit) = client.query_cost_limit {
        let sql = format!("SET XACT_ABORT ON; SET QUERY_GOVERNOR_COST_LIMIT {limit};");
        client.execute(Request::Batch(&sql)).await?;
    }
    Ok(client)
}

async fn connect_driver(
    settings: &ConnectionSettings,
    flushed: Arc<AtomicBool>,
) -> Result<DriverClient> {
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
    let tcp = FlushTracked::new(tcp, flushed).compat_write();
    let client = if let Some(duration) = timeout_duration {
        timeout(duration, DriverClient::connect(config, tcp))
            .await
            .map_err(|_| {
                AppError::new(
                    ErrorKind::Connection,
                    format!("Login timed out after {} ms", settings.timeout_ms),
                )
            })?
            .map_err(|err| AppError::new(ErrorKind::Connection, err.to_string()))?
    } else {
        DriverClient::connect(config, tcp)
            .await
            .map_err(|err| AppError::new(ErrorKind::Connection, err.to_string()))?
    };
    Ok(client)
}
