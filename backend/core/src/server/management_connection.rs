//! The connections of the management listener, and how long an unused one may stay.
//!
//! A connection with no admitted call in progress is idle. Idle connections share a limited number
//! of places, where a newcomer replaces the one idle longest, and close once a fixed time passed
//! since their last request. A connection with an admitted call in progress, such as a console's
//! open stream, holds no such place and is never closed here.

use std::{
    convert::Infallible,
    future::Future,
    io,
    pin::Pin,
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    task::{Context, Poll, Waker},
    time::Duration,
};

use dotcore_domain::{
    listener::{UnprovenCallers, accepted},
    real_time,
    timing::ManagementEntryTiming,
};
use futures_util::{Stream, StreamExt as _, future};
use tokio::{
    io::{AsyncRead, AsyncWrite, ReadBuf},
    net::{TcpListener, TcpStream},
    time::Instant,
};
use tokio_stream::wrappers::TcpListenerStream;
use tonic::transport::server::{Connected, TcpConnectInfo};

/// Yields the connections `listener` accepts, within the idle bounds of `timing`.
pub(super) fn connections(
    listener: TcpListener,
    timing: &ManagementEntryTiming,
) -> impl Stream<Item = Result<ManagementConnection, Infallible>> + Send + 'static {
    let idle = IdlePolicy {
        places: UnprovenCallers::new(timing.idle_connections),
        timeout: timing.connection_idle,
    };
    accepted(TcpListenerStream::new(listener))
        .filter_map(move |stream| future::ready(ManagementConnection::new(stream, idle.clone())))
        .map(Ok)
}

/// One accepted management connection, whose reads and writes fail once it was idle too long or
/// gave its place to a newer one.
pub(super) struct ManagementConnection {
    stream: TcpStream,
    info: ManagementConnectionInfo,
}

impl ManagementConnection {
    /// Starts idle; none for a connection that already ended.
    fn new(stream: TcpStream, idle: IdlePolicy) -> Option<Self> {
        let addresses = TcpConnectInfo {
            local_addr: stream.local_addr().ok(),
            remote_addr: Some(stream.peer_addr().ok()?),
        };
        let activity = Activity {
            state: Mutex::new(ActivityState {
                calls: 0,
                idle: IdleState::Until(idle.start()),
                connection: None,
            }),
            idle,
        };
        Some(Self {
            stream,
            info: ManagementConnectionInfo {
                addresses,
                activity: Arc::new(activity),
            },
        })
    }
}

impl Drop for ManagementConnection {
    fn drop(&mut self) {
        // A call that outlives its connection then takes no place for it.
        self.info.activity.lock().idle = IdleState::Ended;
    }
}

impl Connected for ManagementConnection {
    type ConnectInfo = ManagementConnectionInfo;

    fn connect_info(&self) -> Self::ConnectInfo {
        self.info.clone()
    }
}

impl AsyncRead for ManagementConnection {
    fn poll_read(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        self.info.activity.check_open(context)?;
        Pin::new(&mut self.stream).poll_read(context, buffer)
    }
}

impl AsyncWrite for ManagementConnection {
    fn poll_write(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffer: &[u8],
    ) -> Poll<io::Result<usize>> {
        // A client that stops reading an answer leaves only writes pending.
        self.info.activity.check_open(context)?;
        Pin::new(&mut self.stream).poll_write(context, buffer)
    }

    fn poll_write_vectored(
        mut self: Pin<&mut Self>,
        context: &mut Context<'_>,
        buffers: &[io::IoSlice<'_>],
    ) -> Poll<io::Result<usize>> {
        self.info.activity.check_open(context)?;
        Pin::new(&mut self.stream).poll_write_vectored(context, buffers)
    }

    fn is_write_vectored(&self) -> bool {
        self.stream.is_write_vectored()
    }

    fn poll_flush(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_flush(context)
    }

    fn poll_shutdown(mut self: Pin<&mut Self>, context: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.stream).poll_shutdown(context)
    }
}

/// What a request knows about the connection it came on.
#[derive(Clone)]
pub(super) struct ManagementConnectionInfo {
    addresses: TcpConnectInfo,
    activity: Arc<Activity>,
}

impl ManagementConnectionInfo {
    pub(super) fn addresses(&self) -> TcpConnectInfo {
        self.addresses.clone()
    }

    /// Keeps the connection open until the returned guard drops, for an admitted call.
    pub(super) fn begin_call(&self) -> CallInProgress {
        let mut state = self.activity.lock();
        state.calls += 1;
        if let IdleState::Until(_) = state.idle {
            state.idle = IdleState::Busy;
        }
        CallInProgress(Arc::clone(&self.activity))
    }
}

/// Keeps a management connection from being idle while an admitted call runs.
pub(super) struct CallInProgress(Arc<Activity>);

impl Drop for CallInProgress {
    fn drop(&mut self) {
        let mut state = self.0.lock();
        state.calls -= 1;
        if state.calls == 0
            && let IdleState::Busy = state.idle
        {
            state.idle = IdleState::Until(self.0.idle.start());
            // The connection must poll its new idle time.
            if let Some(connection) = state.connection.take() {
                connection.wake();
            }
        }
    }
}

struct Activity {
    idle: IdlePolicy,
    state: Mutex<ActivityState>,
}

impl Activity {
    /// Fails once the connection's idle time ended, and otherwise wakes `context` when it does.
    fn check_open(&self, context: &mut Context<'_>) -> io::Result<()> {
        let mut state = self.lock();
        if let IdleState::Until(end) = &mut state.idle
            && end.as_mut().poll(context).is_ready()
        {
            state.idle = IdleState::Ended;
        }
        if let IdleState::Ended = state.idle {
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "management connection was idle too long or replaced by a newer one",
            ));
        }
        if !state
            .connection
            .as_ref()
            .is_some_and(|connection| connection.will_wake(context.waker()))
        {
            state.connection = Some(context.waker().clone());
        }
        Ok(())
    }

    fn lock(&self) -> MutexGuard<'_, ActivityState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }
}

struct ActivityState {
    /// Admitted calls in progress.
    calls: usize,
    idle: IdleState,

    /// Wakes the connection's task.
    connection: Option<Waker>,
}

enum IdleState {
    /// An admitted call is in progress.
    Busy,

    /// Idle until this completes; it holds the connection's place.
    Until(Pin<Box<dyn Future<Output = ()> + Send>>),

    /// The connection must close, or already did.
    Ended,
}

/// How long a connection may be idle, and the places idle ones share.
#[derive(Clone)]
struct IdlePolicy {
    places: UnprovenCallers,
    timeout: Duration,
}

impl IdlePolicy {
    /// Takes a place now, and completes once it was replaced or the idle time passed.
    fn start(&self) -> Pin<Box<dyn Future<Output = ()> + Send>> {
        // The address says nothing here: behind the ingress every caller has the same.
        let place = self.places.claim(None);
        let deadline = Instant::now() + self.timeout;
        Box::pin(async move {
            tokio::select! {
                () = place.replaced() => {}
                () = real_time::deadline(deadline) => {}
            }
        })
    }
}
