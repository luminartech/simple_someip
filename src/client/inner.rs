use crate::CapacityKind;
use crate::log::{debug, error, info, trace, warn};
use core::future;
use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};
use core::task::Poll;
use futures_util::future::{Fuse, FusedFuture};
use futures_util::{FutureExt, pin_mut, select_biased};
use heapless::{Deque, index_map::FnvIndexMap};
#[cfg(all(test, feature = "client-tokio"))]
use std::sync::Arc;

#[cfg(all(test, feature = "client-tokio"))]
use crate::tokio_transport::{
    TokioBufferProvider, TokioChannels, TokioSpawner, TokioTimer, TokioTransport,
};
#[cfg(all(test, feature = "client-tokio"))]
use crate::transport::NoE2E;
use crate::{
    Timer,
    client::{
        ClientUpdate, DiscoveryMessage,
        service_registry::{ServiceEndpointInfo, ServiceEndpointKey, ServiceRegistry, TICK},
        session::{SessionTracker, SessionVerdict, TransportKind},
        socket_manager::{ReceivedMessage, SocketManager},
    },
    protocol::{self, Message, MessageType},
    sd_codec::SdSessions,
    traits::{PayloadWireFormat, ServiceOffer},
    transport::{ChannelFactory, E2EHandle, MpscRecv, OneshotSend, UnboundedSend},
};

use super::error::Error;

/// The number of peers whose unicast SD messages the client numbers on
/// their own; see [`SdSessions`].
const SD_UNICAST_PEERS_CAP: usize = 16;

/// The UDP IPv4 endpoint among `options`, or the first TCP one if there is no
/// UDP one.
fn udp_or_tcp_ipv4_endpoint<'a>(
    options: impl Iterator<Item = &'a protocol::sd::Options>,
) -> Option<crate::NetEndpoint> {
    crate::net_endpoint::preferred_ipv4_endpoint(options.filter_map(|option| match *option {
        protocol::sd::Options::IpV4Endpoint { ip, protocol, port } => Some((ip, protocol, port)),
        _ => None,
    }))
}

/// Max depth of the internal control-message queue. Each entry is one
/// in-flight `ControlMessage`. Must be generous enough to absorb bursts
/// from `Client` callers between event-loop ticks.
const REQUEST_QUEUE_CAP: usize = 32;

/// Max number of outstanding unicast request-response pairs. Each entry is
/// a `request_id` awaiting a reply. Must be a power of two.
const PENDING_RESPONSES_CAP: usize = 64;

/// Max number of bound unicast sockets tracked by port. Must be a power of
/// two.
const UNICAST_SOCKETS_CAP: usize = 8;

pub enum ControlMessage<P: PayloadWireFormat + 'static, C: ChannelFactory> {
    SetInterface(Ipv4Addr, C::OneshotSender<Result<(), Error>>),
    BindDiscovery(C::OneshotSender<Result<(), Error>>),
    UnbindDiscovery(C::OneshotSender<Result<(), Error>>),
    SendSD(
        SocketAddrV4,
        P::SdHeader,
        C::OneshotSender<Result<(), Error>>,
    ),
    AddEndpoint(
        ServiceEndpointKey,
        u16, // instance_id
        u16, // local_port
        C::OneshotSender<Result<(), Error>>,
    ),
    RemoveEndpoint(ServiceEndpointKey, C::OneshotSender<Result<(), Error>>),
    SendToService {
        key: ServiceEndpointKey,
        message: Message<P>,
        /// Fires when the UDP send completes (or errors on lookup/bind).
        send_complete: C::OneshotSender<Result<(), Error>>,
        /// Fires when a matching unicast response arrives.
        response: C::OneshotSender<Result<P, Error>>,
    },
    Subscribe {
        key: ServiceEndpointKey,
        major_version: u8,
        ttl: u32,
        event_group_id: u16,
        client_port: u16,
        response: C::OneshotSender<Result<(), Error>>,
    },
    QueryRebootFlag(C::OneshotSender<Result<crate::protocol::sd::RebootFlag, Error>>),
    /// Test-only: restart the SD session counters, with the multicast one
    /// wrapped or not, to simulate a long-running client without sending
    /// 65k SD messages. Fires the accompanying oneshot once applied.
    #[cfg(all(test, feature = "client-tokio"))]
    ForceSdSessionWrappedForTest(bool, C::OneshotSender<Result<(), Error>>),
}

impl<P: PayloadWireFormat + 'static, C: ChannelFactory> core::fmt::Debug for ControlMessage<P, C> {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::SetInterface(addr, _) => f.debug_tuple("SetInterface").field(addr).finish(),
            Self::BindDiscovery(_) => f.write_str("BindDiscovery"),
            Self::UnbindDiscovery(_) => f.write_str("UnbindDiscovery"),
            Self::SendSD(addr, header, _) => {
                f.debug_tuple("SendSD").field(addr).field(header).finish()
            }
            Self::AddEndpoint(key, instance_id, local_port, _) => f
                .debug_tuple("AddEndpoint")
                .field(key)
                .field(instance_id)
                .field(local_port)
                .finish(),
            Self::RemoveEndpoint(key, _) => f.debug_tuple("RemoveEndpoint").field(key).finish(),
            Self::SendToService { key, message, .. } => f
                .debug_struct("SendToService")
                .field("key", key)
                .field("message", message)
                .finish_non_exhaustive(),
            Self::Subscribe {
                key,
                event_group_id,
                ..
            } => f
                .debug_struct("Subscribe")
                .field("key", key)
                .field("event_group_id", event_group_id)
                .finish_non_exhaustive(),
            Self::QueryRebootFlag(_) => f.write_str("QueryRebootFlag"),
            #[cfg(all(test, feature = "client-tokio"))]
            Self::ForceSdSessionWrappedForTest(b, _) => f
                .debug_tuple("ForceSdSessionWrappedForTest")
                .field(b)
                .finish(),
        }
    }
}

impl<P, C> ControlMessage<P, C>
where
    P: PayloadWireFormat + Send + 'static,
    C: ChannelFactory,
    Result<(), Error>: crate::transport::OneshotPooled<C>,
    Result<P, Error>: crate::transport::OneshotPooled<C>,
    Result<crate::protocol::sd::RebootFlag, Error>: crate::transport::OneshotPooled<C>,
{
    #[must_use]
    pub fn set_interface(interface: Ipv4Addr) -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (receiver, Self::SetInterface(interface, sender))
    }
    #[must_use]
    pub fn bind_discovery() -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (receiver, Self::BindDiscovery(sender))
    }
    #[must_use]
    pub fn unbind_discovery() -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (receiver, Self::UnbindDiscovery(sender))
    }

    #[must_use]
    pub fn send_sd(
        socket_addr: SocketAddrV4,
        header: P::SdHeader,
    ) -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (receiver, Self::SendSD(socket_addr, header, sender))
    }
    #[must_use]
    pub fn add_endpoint(
        key: ServiceEndpointKey,
        instance_id: u16,
        local_port: u16,
    ) -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (
            receiver,
            Self::AddEndpoint(key, instance_id, local_port, sender),
        )
    }

    #[must_use]
    pub fn remove_endpoint(
        key: ServiceEndpointKey,
    ) -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (receiver, Self::RemoveEndpoint(key, sender))
    }

    #[allow(clippy::type_complexity)]
    #[must_use]
    pub fn send_to_service(
        key: ServiceEndpointKey,
        message: Message<P>,
    ) -> (
        C::OneshotReceiver<Result<(), Error>>,
        C::OneshotReceiver<Result<P, Error>>,
        Self,
    ) {
        let (send_complete_tx, send_complete_rx) = C::oneshot();
        let (response_tx, response_rx) = C::oneshot();
        (
            send_complete_rx,
            response_rx,
            Self::SendToService {
                key,
                message,
                send_complete: send_complete_tx,
                response: response_tx,
            },
        )
    }

    #[must_use]
    pub fn subscribe(
        key: ServiceEndpointKey,
        major_version: u8,
        ttl: u32,
        event_group_id: u16,
        client_port: u16,
    ) -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (
            receiver,
            Self::Subscribe {
                key,
                major_version,
                ttl,
                event_group_id,
                client_port,
                response: sender,
            },
        )
    }

    #[must_use]
    pub fn query_reboot_flag() -> (
        C::OneshotReceiver<Result<crate::protocol::sd::RebootFlag, Error>>,
        Self,
    ) {
        let (sender, receiver) = C::oneshot();
        (receiver, Self::QueryRebootFlag(sender))
    }

    #[cfg(all(test, feature = "client-tokio"))]
    #[must_use]
    pub fn force_sd_session_wrapped_for_test(
        wrapped: bool,
    ) -> (C::OneshotReceiver<Result<(), Error>>, Self) {
        let (sender, receiver) = C::oneshot();
        (
            receiver,
            Self::ForceSdSessionWrappedForTest(wrapped, sender),
        )
    }

    /// Consume this message and notify its oneshot senders with
    /// `Error::Capacity(structure_name)` instead of silently dropping them.
    ///
    /// Dropping the senders would let the awaiting `oneshot::Receiver`s
    /// resolve to `RecvError`, which the public APIs currently `.unwrap()`
    /// — that would panic callers under load. Delivering an explicit
    /// `Err(Error::Capacity(..))` turns a would-be panic into a normal
    /// `Result` with a stable, descriptive error.
    fn reject_with_capacity(self, structure_name: crate::CapacityKind) {
        match self {
            Self::SetInterface(_, response)
            | Self::BindDiscovery(response)
            | Self::UnbindDiscovery(response)
            | Self::SendSD(_, _, response)
            | Self::AddEndpoint(_, _, _, response)
            | Self::RemoveEndpoint(_, response)
            | Self::Subscribe { response, .. } => {
                let _ = response.send(Err(Error::Capacity(structure_name)));
            }
            Self::SendToService {
                send_complete,
                response,
                ..
            } => {
                let _ = send_complete.send(Err(Error::Capacity(structure_name)));
                let _ = response.send(Err(Error::Capacity(structure_name)));
            }
            Self::QueryRebootFlag(response) => {
                let _ = response.send(Err(Error::Capacity(structure_name)));
            }
            #[cfg(all(test, feature = "client-tokio"))]
            Self::ForceSdSessionWrappedForTest(_, response) => {
                let _ = response.send(Err(Error::Capacity(structure_name)));
            }
        }
    }
}

pub(super) struct Inner<
    PayloadDefinitions: PayloadWireFormat + 'static,
    Tm: Timer,
    R: E2EHandle + Clone,
    C: ChannelFactory,
    D,
> {
    /// MPSC Receiver used to receive control messages from outer client
    control_receiver: C::BoundedReceiver<ControlMessage<PayloadDefinitions, C>, 4>,
    /// Queue of pending control messages to process
    request_queue: Deque<ControlMessage<PayloadDefinitions, C>, REQUEST_QUEUE_CAP>,
    /// Pending request-responses keyed by `request_id` (`client_id` << 16 | `session_counter`).
    /// Set by `SendToService`, cleared when a matching unicast arrives or,
    /// once the map is full, when its caller has stopped waiting.
    pending_responses: FnvIndexMap<
        u32,
        C::OneshotSender<Result<PayloadDefinitions, Error>>,
        PENDING_RESPONSES_CAP,
    >,
    /// Unbounded sender used to send updates to outer client
    update_sender: C::UnboundedSender<ClientUpdate<PayloadDefinitions>>,
    /// Target interface for sockets
    interface: Ipv4Addr,
    /// Socket manager for service discovery if bound (multicast: `INADDR_ANY`
    /// + group join; also sends outgoing SD)
    discovery_socket: Option<SocketManager<PayloadDefinitions, C>>,
    /// Receive-only UNICAST service-discovery socket (interface-IP bound) if
    /// bound. Diverts the sensor's unicast SD off `discovery_socket` so the
    /// unicast and multicast SD session domains get separate `SessionTracker`
    /// keys (prevents interleaved-counter false reboots).
    discovery_unicast_socket: Option<SocketManager<PayloadDefinitions, C>>,
    /// Socket managers for unicast messages, keyed by local port
    unicast_sockets: FnvIndexMap<u16, SocketManager<PayloadDefinitions, C>, UNICAST_SOCKETS_CAP>,
    /// Per-sender SD session state for reboot detection
    session_tracker: SessionTracker,
    /// Registry of known service endpoints (auto-populated from SD + manual)
    service_registry: ServiceRegistry,
    /// Internal flag to continue run loop
    run: bool,
    /// Client ID for SOME/IP request headers (upper 16 bits of request ID)
    client_id: u16,
    /// Incrementing session counter for SOME/IP request headers (lower 16 bits of request ID)
    session_counter: u16,
    /// Numbers the SD messages the client sends. Kept across discovery
    /// socket rebinds, which would otherwise signal a reboot to peers.
    sd_sessions: SdSessions<SD_UNICAST_PEERS_CAP>,
    /// Checks received and protects sent payloads.
    e2e: R,
    /// Enable multicast loopback on SD sockets for same-host testing
    multicast_loopback: bool,
    /// Bind dispatch — abstracts the bind-and-spawn step over either a
    /// [`Spawner`](crate::transport::Spawner) (Send-required) or a
    /// [`LocalSpawner`](crate::transport::LocalSpawner) (single-task)
    /// path. Holds the [`TransportFactory`](crate::transport::TransportFactory)
    /// and the spawner internally; see
    /// [`crate::client::bind_dispatch`] for the two impls.
    dispatch: D,
    /// Phantom data to represent the generic message definitions, and the
    /// [`Timer`] [`Self::run_future`] sleeps on.
    phantom: core::marker::PhantomData<(PayloadDefinitions, Tm)>,
}

impl<P: PayloadWireFormat, Tm: Timer, R: E2EHandle + Clone, C: ChannelFactory, D> core::fmt::Debug
    for Inner<P, Tm, R, C, D>
{
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("Inner")
            .field("interface", &self.interface)
            .field("session_tracker", &self.session_tracker)
            .field("run", &self.run)
            .field("client_id", &self.client_id)
            .field("session_counter", &self.session_counter)
            .finish_non_exhaustive()
    }
}

impl<PayloadDefinitions, Tm, R, C, D> Inner<PayloadDefinitions, Tm, R, C, D>
where
    PayloadDefinitions: PayloadWireFormat + Clone + core::fmt::Debug + Send + 'static,
    Tm: Timer + 'static,
    R: E2EHandle + Clone,
    C: ChannelFactory,
    D: crate::client::bind_dispatch::BindDispatch<PayloadDefinitions, C, R> + 'static,
    // Channel-bound bundle (see comment in `client::mod`).
    Result<(), Error>: crate::transport::OneshotPooled<C>,
    Result<PayloadDefinitions, Error>: crate::transport::OneshotPooled<C>,
    Result<crate::protocol::sd::RebootFlag, Error>: crate::transport::OneshotPooled<C>,
    ControlMessage<PayloadDefinitions, C>: crate::transport::BoundedPooled<C, 4>,
    super::socket_manager::SendMessage<PayloadDefinitions, C>:
        crate::transport::BoundedPooled<C, 16>,
    Result<super::socket_manager::ReceivedMessage<PayloadDefinitions>, Error>:
        crate::transport::BoundedPooled<C, 16>,
    super::ClientUpdate<PayloadDefinitions>: crate::transport::UnboundedPooled<C>,
{
    /// Construct an `Inner` and return the control/update channels plus
    /// the run-loop future.
    ///
    /// The dispatch is one of [`SpawnerDispatch`] (Send-required) or
    /// [`LocalSpawnerDispatch`] (single-task) — the
    /// `Client::new_with_deps` / `Client::new_with_deps_local` public
    /// constructors pick the right one. The returned future inherits
    /// the dispatch's auto-trait set: `Send` if the dispatch is
    /// Send-aware and all dependencies are `Send`, `!Send` otherwise.
    ///
    /// [`SpawnerDispatch`]: super::bind_dispatch::SpawnerDispatch
    /// [`LocalSpawnerDispatch`]: super::bind_dispatch::LocalSpawnerDispatch
    #[allow(clippy::type_complexity)]
    pub fn build(
        interface: Ipv4Addr,
        e2e: R,
        multicast_loopback: bool,
        dispatch: D,
        timer: Tm,
    ) -> (
        C::BoundedSender<ControlMessage<PayloadDefinitions, C>, 4>,
        C::UnboundedReceiver<ClientUpdate<PayloadDefinitions>>,
        impl core::future::Future<Output = ()> + 'static,
    ) {
        info!("Initializing SOME/IP Client");
        let (control_sender, control_receiver) = C::bounded::<_, 4>();
        let (update_sender, update_receiver) = C::unbounded();
        let inner = Self {
            control_receiver,
            request_queue: Deque::new(),
            pending_responses: FnvIndexMap::new(),
            update_sender,
            interface,
            discovery_socket: None,
            discovery_unicast_socket: None,
            unicast_sockets: FnvIndexMap::new(),
            session_tracker: SessionTracker::default(),
            service_registry: ServiceRegistry::default(),
            run: true,
            client_id: 0x1234,
            session_counter: 1,
            sd_sessions: SdSessions::new(),
            e2e,
            multicast_loopback,
            dispatch,
            phantom: core::marker::PhantomData,
        };
        (control_sender, update_receiver, inner.run_future(timer))
    }

    async fn bind_discovery(&mut self) -> Result<(), Error> {
        if self.discovery_socket.is_some() {
            Ok(())
        } else {
            let socket = self
                .dispatch
                .bind_discovery(self.interface, self.e2e.clone(), self.multicast_loopback)
                .await?;
            self.discovery_socket = Some(socket);
            // Receive-only unicast SD socket bound to the interface IP — see
            // `discovery_unicast_socket`. Best-effort: if the unicast bind
            // fails, multicast discovery still works (we just lose the
            // unicast-domain split), so don't fail the whole bind.
            match self
                .dispatch
                .bind_discovery_unicast(self.interface, self.e2e.clone())
                .await
            {
                Ok(unicast) => self.discovery_unicast_socket = Some(unicast),
                Err(e) => error!("Failed to bind unicast discovery socket: {:?}", e),
            }
            Ok(())
        }
    }

    // Dropping the receiver kills the loop
    async fn unbind_discovery(&mut self) {
        debug!("Unbinding Discovery socket.");
        if let Some(socket) = self.discovery_socket.take() {
            socket.shut_down().await;
        }
        if let Some(socket) = self.discovery_unicast_socket.take() {
            socket.shut_down().await;
        }
    }

    fn set_interface(&mut self, interface: Ipv4Addr) {
        self.interface = interface;
    }

    async fn bind_unicast(&mut self, port: u16) -> Result<u16, Error> {
        if port != 0
            && let Some(socket) = self.unicast_sockets.get(&port)
        {
            return Ok(socket.port());
        }
        // Check capacity before asking the OS for a port so we don't
        // bind-then-drop a socket we can't track.
        if self.unicast_sockets.len() >= UNICAST_SOCKETS_CAP {
            warn!(
                "unicast_sockets at capacity ({}); refusing new bind of port {}",
                UNICAST_SOCKETS_CAP, port
            );
            return Err(Error::Capacity(CapacityKind::UnicastSockets));
        }
        let unicast_socket = self.dispatch.bind_unicast(port, self.e2e.clone()).await?;
        let bound_port = unicast_socket.port();
        // Capacity was checked above, so insert cannot report "full" here.
        // A defensive check guards against a future refactor that changes
        // the ordering.
        if self
            .unicast_sockets
            .insert(bound_port, unicast_socket)
            .is_err()
        {
            error!(
                "unicast_sockets insert failed after capacity check passed — invariant violation"
            );
            return Err(Error::Capacity(CapacityKind::UnicastSockets));
        }
        debug!("Bound unicast socket on port {}", bound_port);
        Ok(bound_port)
    }

    /// Tracks the caller's response channel against `request_id` so a
    /// future unicast reply can be routed back. When the
    /// `pending_responses` map is full, it first drops every entry whose
    /// caller has stopped waiting. If the map is still at
    /// `PENDING_RESPONSES_CAP`, the `response` sender is recovered from the failed `insert` and used
    /// to deliver `Err(Error::Capacity(CapacityKind::PendingResponses))` — the
    /// caller's `PendingResponse::response().await` resolves cleanly
    /// instead of panicking on the `RecvError` that dropping the Sender
    /// would have produced. If `request_id` is reused while an older
    /// pending entry still exists (e.g. after a `session_counter`
    /// wrap-around), the displaced sender is likewise completed with
    /// `Err(Error::Capacity(CapacityKind::PendingResponses))` rather than being
    /// silently dropped — the caller awaiting the previous request
    /// sees a clean error instead of a `RecvError` panic. Any reply
    /// that later arrives for a dropped `request_id` is surfaced on
    /// the update stream via `ClientUpdate::Unicast`, or
    /// `ClientUpdate::ErrorReply` for an error reply, instead of matching a
    /// pending entry.
    fn track_or_reject_pending_response(
        &mut self,
        request_id: u32,
        response: C::OneshotSender<Result<PayloadDefinitions, Error>>,
    ) {
        if self.pending_responses.len() == PENDING_RESPONSES_CAP {
            self.pending_responses
                .retain(|_, pending| !pending.is_closed());
        }
        match self.pending_responses.insert(request_id, response) {
            Ok(None) => {}
            Ok(Some(displaced_response)) => {
                // `request_id` reuse is expected once `session_counter`
                // wraps every ~65k requests on a long-lived client, and
                // legitimate when the previous request is still pending.
                // The displaced sender carries `Error::Capacity` to its
                // awaiter; logging at `warn!` per wrap floods ops dashboards
                // for a routine event, so demote to `debug!`.
                debug!(
                    "pending_responses already contained request_id \
                     0x{:08X}; replacing existing pending response",
                    request_id
                );
                let _ =
                    displaced_response.send(Err(Error::Capacity(CapacityKind::PendingResponses)));
            }
            Err((_req_id, response)) => {
                warn!(
                    "pending_responses at capacity ({}); response tracking \
                     dropped for request_id 0x{:08X}",
                    PENDING_RESPONSES_CAP, request_id
                );
                let _ = response.send(Err(Error::Capacity(CapacityKind::PendingResponses)));
            }
        }
    }

    async fn receive_discovery(
        socket_manager: &mut Option<SocketManager<PayloadDefinitions, C>>,
    ) -> Result<
        (
            SocketAddr,
            protocol::Header,
            <PayloadDefinitions as PayloadWireFormat>::SdHeader,
        ),
        Error,
    > {
        let Some(socket) = socket_manager else {
            // If we don't have a receiver, return a future that never resolves
            return future::pending().await;
        };
        let Some(result) = socket.receive().await else {
            // Socket loop has exited. Evict the dead manager so
            // subsequent polls don't busy-loop on a closed receiver —
            // instead they fall through to the `future::pending()`
            // arm and wait until the user re-binds discovery (e.g.
            // via SetInterface).
            *socket_manager = None;
            return Err(Error::SocketClosedUnexpectedly);
        };
        let ReceivedMessage {
            header,
            payload,
            source,
            ..
        } = result?;
        let message = Message::new(header, payload?);
        let someip_header = message.header().clone();
        if let Some(sd_header) = message.sd_header() {
            Ok((source, someip_header, Clone::clone(sd_header)))
        } else {
            Err(Error::UnexpectedDiscoveryMessage(someip_header))
        }
    }

    /// Process one received SD datagram: feed every service-instance entry to
    /// the reboot [`SessionTracker`] under `transport`, refresh the service
    /// registry, and emit `SenderRebooted` / `DiscoveryUpdated`. Shared by the
    /// multicast and unicast discovery receive arms so each transport's SD
    /// session counter is tracked on its own key — without this split the
    /// sensor's interleaved multicast/unicast session counters look like
    /// perpetual reboots.
    ///
    /// [`SessionTracker`]: super::session::SessionTracker
    #[allow(clippy::too_many_arguments)]
    fn handle_discovery_datagram(
        source: SocketAddr,
        transport: TransportKind,
        someip_header: protocol::Header,
        sd_header: <PayloadDefinitions as PayloadWireFormat>::SdHeader,
        session_tracker: &mut SessionTracker,
        service_registry: &mut ServiceRegistry,
        e2e: &R,
        update_sender: &C::UnboundedSender<ClientUpdate<PayloadDefinitions>>,
    ) {
        // Extract session ID from SOME/IP request_id (lower 16 bits)
        let session_id = (someip_header.request_id() & 0xFFFF) as u16;
        let sd_payload = PayloadDefinitions::new_sd_payload(&sd_header);
        // Extract reboot flag from the SD payload flags
        let reboot_flag = sd_payload.sd_flags().map_or(
            crate::protocol::sd::RebootFlag::Continuous,
            crate::protocol::sd::Flags::reboot,
        );

        // Track sender session/reboot state for every SD entry that identifies
        // a service instance, not only offer/stop-offer entries — keyed per
        // transport so multicast and unicast domains don't collide. This
        // ensures reboot detection works for all SD traffic (FindService,
        // Subscribe, SubscribeAck, etc.).
        let mut rebooted = false;
        sd_payload.for_each_service_instance(|svc_id, inst_id| {
            let verdict =
                session_tracker.check(source, transport, svc_id, inst_id, session_id, reboot_flag);
            if verdict == SessionVerdict::Reboot {
                rebooted = true;
            }
        });

        // Auto-populate service registry from offer/stop-offer SD entries.
        sd_payload.for_each_service_offer(|offer| match offer {
            ServiceOffer::Stop { instance } => {
                let removed = service_registry.remove_offered_instance(
                    instance.service.service_id(),
                    instance.service.instance_id(),
                    instance.service.major_version(),
                    source.ip(),
                );
                trace!(
                    "Registry: removed {} endpoint(s) of 0x{:04X}.0x{:04X} v{} offered by {}",
                    removed,
                    instance.service.service_id(),
                    instance.service.instance_id(),
                    instance.service.major_version(),
                    source.ip(),
                );
            }
            ServiceOffer::Offer { instance, options } => {
                let Some(endpoint) = udp_or_tcp_ipv4_endpoint(options) else {
                    debug!(
                        "Offer for 0x{:04X}.0x{:04X} references no IPv4 endpoint, skipping",
                        instance.service.service_id(),
                        instance.service.instance_id(),
                    );
                    return;
                };
                // Per AUTOSAR §4.2.1.3 the wire identity of a service
                // instance is the service id + the offered socket; the
                // instance id is data, stored in the value for use by
                // SubscribeEventgroup entries.
                let key = ServiceEndpointKey {
                    service_id: instance.service.service_id(),
                    endpoint,
                };
                let info = ServiceEndpointInfo {
                    instance_id: instance.service.instance_id(),
                    local_port: 0,
                    major_version: instance.service.major_version(),
                    minor_version: instance.minor_version,
                    offered_by: Some(source.ip()),
                    ticks_left: ServiceEndpointInfo::ticks_for_ttl(instance.ttl),
                };
                if service_registry.record_offer(key, info).is_ok() {
                    trace!(
                        "Registry: added 0x{:04X} -> {:?} (instance 0x{:04X})",
                        instance.service.service_id(),
                        endpoint,
                        instance.service.instance_id(),
                    );
                } else {
                    warn!(
                        "Registry full; dropped offer for 0x{:04X} at {:?}",
                        instance.service.service_id(),
                        endpoint,
                    );
                }
            }
        });

        if rebooted {
            // A rebooted sender restarts its E2E counter at zero, so drop our
            // stored per-source receive state for it; otherwise its first
            // post-reboot frame would read as out-of-sequence.
            e2e.reset_source(source.ip());
            let _ = update_sender.send_now(ClientUpdate::SenderRebooted(source));
        }

        let discovery_msg = DiscoveryMessage {
            source,
            someip_header,
            sd_header,
        };
        let _ = update_sender.send_now(ClientUpdate::DiscoveryUpdated(discovery_msg));
    }

    /// Receive from any bound unicast socket. Returns the first message ready
    /// from any socket. If no sockets are bound, returns a future that never resolves.
    ///
    /// A unicast socket whose loop has exited (`poll_receive` returns
    /// `Poll::Ready(None)`) is evicted from the map immediately rather
    /// than having `Err(SocketClosedUnexpectedly)` returned once per
    /// poll forever, which would CPU-pin the run-loop and flood the
    /// update stream.
    async fn receive_any_unicast(
        unicast_sockets: &mut FnvIndexMap<
            u16,
            SocketManager<PayloadDefinitions, C>,
            UNICAST_SOCKETS_CAP,
        >,
    ) -> Result<ReceivedMessage<PayloadDefinitions>, Error> {
        if unicast_sockets.is_empty() {
            return future::pending().await;
        }

        core::future::poll_fn(|cx| {
            // Collect ports of any sockets that report `Ready(None)`
            // (loop has exited). Evict them after the iteration so we
            // do not mutate the map while iterating it.
            let mut dead_ports: heapless::Vec<u16, UNICAST_SOCKETS_CAP> = heapless::Vec::new();
            let mut delivered: Option<Result<ReceivedMessage<PayloadDefinitions>, Error>> = None;
            for (port, socket) in unicast_sockets.iter_mut() {
                if let Poll::Ready(result) = socket.poll_receive(cx) {
                    match result {
                        Some(msg) => {
                            delivered = Some(msg);
                            break;
                        }
                        None => {
                            // Mark for eviction; keep scanning others.
                            let _ = dead_ports.push(*port);
                        }
                    }
                }
            }
            for port in &dead_ports {
                // Removing the `SocketManager` drops its channel ends, so the
                // spawned socket-loop future returns and is dropped. That drop
                // releases its `BufferLease` (#125), freeing the pool slot for
                // the next bind — no explicit buffer release is needed here.
                unicast_sockets.swap_remove(port);
                crate::log::warn!("Unicast socket on port {port} closed; evicted from registry");
            }
            if let Some(msg) = delivered {
                Poll::Ready(msg)
            } else if unicast_sockets.is_empty() {
                // The last socket just got evicted; fall through to a
                // pending state so the next bind triggers a fresh poll.
                Poll::Pending
            } else if !dead_ports.is_empty() {
                // At least one socket got evicted but others remain;
                // re-poll so the caller observes the next ready event
                // promptly instead of waiting on a stale waker.
                cx.waker().wake_by_ref();
                Poll::Pending
            } else {
                Poll::Pending
            }
        })
        .await
    }

    #[allow(clippy::too_many_lines)]
    async fn handle_control_message(&mut self) {
        if let Some(active_request) = self.request_queue.pop_front() {
            match active_request {
                ControlMessage::SetInterface(interface, response) => {
                    if self.discovery_socket.is_some() {
                        info!(
                            "Discovery socket currently bound to interface: {}, unbinding.",
                            self.interface
                        );
                        self.unbind_discovery().await;
                        // Re-enqueue after pop. The slot we popped is free,
                        // so `push_front` should never fail here — but if a
                        // future refactor breaks that invariant, reject via
                        // the capacity path instead of silently dropping the
                        // response oneshot (matches the primary `push_back`
                        // overflow arm in the control-channel receiver).
                        if let Err(rejected) = self
                            .request_queue
                            .push_front(ControlMessage::SetInterface(interface, response))
                        {
                            error!("request_queue push_front failed after pop — invariant broken");
                            rejected.reject_with_capacity(CapacityKind::RequestQueue);
                        }
                        return;
                    }
                    if self.interface != interface {
                        self.set_interface(interface);
                        // See re-enqueue note above.
                        if let Err(rejected) = self
                            .request_queue
                            .push_front(ControlMessage::SetInterface(interface, response))
                        {
                            error!("request_queue push_front failed after pop — invariant broken");
                            rejected.reject_with_capacity(CapacityKind::RequestQueue);
                        }
                        return;
                    }
                    // Reaching here: discovery is not bound AND
                    // `interface == self.interface`. Do nothing — the
                    // user expressed no change of intent. Previously
                    // this branch silently called `bind_discovery()`
                    // as a side effect, which surprised callers
                    // probing the current interface via
                    // `client.set_interface(client.interface()).await`.
                    debug!("SetInterface: no-op (interface unchanged, discovery not bound)");
                    if response.send(Ok(())).is_err() {
                        debug!("SetInterface: caller dropped the response receiver");
                    }
                }
                ControlMessage::BindDiscovery(response) => {
                    let result = self.bind_discovery().await;
                    if response.send(result).is_err() {
                        debug!("BindDiscovery: caller dropped the response receiver");
                    }
                }
                ControlMessage::UnbindDiscovery(response) => {
                    self.unbind_discovery().await;
                    if response.send(Ok(())).is_err() {
                        debug!("UnbindDiscovery: caller dropped the response receiver");
                    }
                }
                ControlMessage::SendSD(target, mut header, response) => {
                    // SD Message, If the discovery socket is not bound, bind it
                    match &mut self.discovery_socket {
                        None => {
                            match self.bind_discovery().await {
                                Ok(()) => {
                                    // See re-enqueue note on SetInterface above.
                                    if let Err(rejected) = self.request_queue.push_front(
                                        ControlMessage::SendSD(target, header, response),
                                    ) {
                                        error!(
                                            "request_queue push_front failed after pop — invariant broken"
                                        );
                                        rejected.reject_with_capacity(CapacityKind::RequestQueue);
                                    }
                                }
                                Err(e) => {
                                    error!(
                                        "Failed to bind discovery socket for sending SD message: {:?}",
                                        e
                                    );
                                    if response.send(Err(e)).is_err() {
                                        debug!(
                                            "SendSD (bind-err path): caller dropped the response receiver"
                                        );
                                    }
                                }
                            }
                        }
                        Some(discovery_socket) => {
                            let session = self.sd_sessions.next_to(*target.ip());
                            PayloadDefinitions::set_reboot_flag(&mut header, session.reboot());
                            // `new_sd` sizes the header and can fail (see its
                            // `# Errors`); report it rather than send a
                            // mis-declared length.
                            match Message::<PayloadDefinitions>::new_sd(
                                u32::from(session.id()),
                                &header,
                            ) {
                                Ok(message) => {
                                    debug!("Sending {:?} to {}", &message, target);
                                    let send_result = discovery_socket.send(target, message).await;
                                    if response.send(send_result).is_err() {
                                        debug!("SendSD: caller dropped the response receiver");
                                    }
                                }
                                Err(e) => {
                                    debug!("SendSD: sizing the SD header failed: {e}");
                                    if response.send(Err(e.into())).is_err() {
                                        debug!(
                                            "SendSD (size-err path): caller dropped the response receiver"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
                ControlMessage::AddEndpoint(key, instance_id, local_port, response) => {
                    let insert_result =
                        self.service_registry
                            .add_endpoint(key, instance_id, local_port);
                    let outcome = if insert_result.is_ok() {
                        debug!(
                            "Added endpoint for service 0x{:04X} -> {:?}",
                            key.service_id, key.endpoint,
                        );
                        Ok(())
                    } else {
                        warn!(
                            "service_registry at capacity ({}); cannot add 0x{:04X} at {:?}",
                            crate::client::service_registry::SERVICE_REGISTRY_CAP,
                            key.service_id,
                            key.endpoint,
                        );
                        Err(Error::Capacity(CapacityKind::ServiceRegistry))
                    };
                    if response.send(outcome).is_err() {
                        debug!("AddEndpoint: caller dropped the response receiver");
                    }
                }
                ControlMessage::RemoveEndpoint(key, response) => {
                    self.service_registry.remove(key);
                    debug!(
                        "Removed endpoint for service 0x{:04X} at {:?}",
                        key.service_id, key.endpoint,
                    );
                    if response.send(Ok(())).is_err() {
                        debug!("RemoveEndpoint: caller dropped the response receiver");
                    }
                }
                ControlMessage::SendToService {
                    key,
                    mut message,
                    send_complete,
                    response,
                } => {
                    let Some(endpoint_info) = self.service_registry.get(key) else {
                        let _ = send_complete.send(Err(Error::ServiceNotFound));
                        return;
                    };
                    let desired_port = endpoint_info.local_port;
                    // The send target is the key's endpoint; today's
                    // transports are IPv4 + UDP only.
                    let (SocketAddr::V4(target), crate::TransportProtocol::Udp) =
                        (key.endpoint.addr, key.endpoint.protocol)
                    else {
                        let _ = send_complete.send(Err(Error::UnsupportedEndpoint(key.endpoint)));
                        return;
                    };

                    let source_port = if desired_port == 0 {
                        // Ephemeral: auto-bind only if no sockets exist, then use first
                        if self.unicast_sockets.is_empty() {
                            match self.bind_unicast(0).await {
                                Ok(port) => {
                                    debug!("Auto-bound unicast on port {} for SendToService", port);
                                    port
                                }
                                Err(e) => {
                                    let _ = send_complete.send(Err(e));
                                    return;
                                }
                            }
                        } else {
                            *self.unicast_sockets.keys().next().unwrap()
                        }
                    } else {
                        // Specific port: bind if not already bound
                        match self.bind_unicast(desired_port).await {
                            Ok(port) => port,
                            Err(e) => {
                                let _ = send_complete.send(Err(e));
                                return;
                            }
                        }
                    };
                    let socket = self.unicast_sockets.get_mut(&source_port).unwrap();

                    // Stamp request ID with the CURRENT session counter,
                    // but only advance it on successful send. A failed
                    // send should not chew through the 16-bit session
                    // space — under transient transport failure that
                    // could wrap toward in-flight pending_responses
                    // far faster than expected.
                    let request_id =
                        (u32::from(self.client_id) << 16) | u32::from(self.session_counter);
                    message.set_request_id(request_id);

                    let send_result = socket.send(target, message).await;
                    match send_result {
                        Ok(()) => {
                            // Advance the counter only after a real
                            // wire transmission. Skip 0 on wrap.
                            self.session_counter = self.session_counter.wrapping_add(1);
                            if self.session_counter == 0 {
                                self.session_counter = 1;
                            }
                            let _ = send_complete.send(Ok(()));
                            self.track_or_reject_pending_response(request_id, response);
                        }
                        Err(e) => {
                            let _ = send_complete.send(Err(e));
                        }
                    }
                }
                #[cfg(all(test, feature = "client-tokio"))]
                ControlMessage::ForceSdSessionWrappedForTest(wrapped, response) => {
                    let reboot = if wrapped {
                        crate::protocol::sd::RebootFlag::Continuous
                    } else {
                        crate::protocol::sd::RebootFlag::RecentlyRebooted
                    };
                    self.sd_sessions = SdSessions::with_multicast(
                        crate::sd_codec::SdSessionCounter::resume(0, reboot),
                    );
                    let _ = response.send(Ok(()));
                }
                ControlMessage::QueryRebootFlag(response) => {
                    let flag = self.sd_sessions.multicast().reboot_flag();
                    if response.send(Ok(flag)).is_err() {
                        debug!("QueryRebootFlag: caller dropped the response receiver");
                    }
                }
                ControlMessage::Subscribe {
                    key,
                    major_version,
                    ttl,
                    event_group_id,
                    client_port,
                    response,
                } => {
                    // Look up endpoint from service registry; the
                    // instance id travels in the value ([PRS_SOMEIP_00162])
                    // but SubscribeEventgroup entries carry it on the wire.
                    let Some(reg) = self.service_registry.get(key) else {
                        if response.send(Err(Error::ServiceNotFound)).is_err() {
                            debug!(
                                "Subscribe (ServiceNotFound): caller dropped the response receiver (expected for subscribe_no_wait)"
                            );
                        }
                        return;
                    };
                    let instance_id = reg.instance_id;
                    // Subscribes go to the provider's socket; today's
                    // transports are IPv4 + UDP only.
                    let (SocketAddr::V4(provider), crate::TransportProtocol::Udp) =
                        (key.endpoint.addr, key.endpoint.protocol)
                    else {
                        let _ = response.send(Err(Error::UnsupportedEndpoint(key.endpoint)));
                        return;
                    };

                    // Bind unicast on the requested port (0 = ephemeral)
                    let unicast_port = match self.bind_unicast(client_port).await {
                        Ok(port) => {
                            debug!("Bound unicast on port {} for Subscribe", port);
                            port
                        }
                        Err(e) => {
                            if response.send(Err(e)).is_err() {
                                debug!(
                                    "Subscribe (bind-err): caller dropped the response receiver"
                                );
                            }
                            return;
                        }
                    };

                    // Auto-bind discovery if not bound (re-queue like SendSD does)
                    match &mut self.discovery_socket {
                        None => match self.bind_discovery().await {
                            Ok(()) => {
                                // Re-enqueue the Subscribe carrying the
                                // ALREADY-bound `unicast_port` so pass-2
                                // hits the `bind_unicast` dedupe path
                                // instead of allocating a second
                                // ephemeral socket. Carrying the
                                // original `client_port=0` would
                                // re-bind ephemerally and leak the
                                // original socket into
                                // `unicast_sockets` until the slot cap
                                // hit.
                                if let Err(rejected) =
                                    self.request_queue.push_front(ControlMessage::Subscribe {
                                        key,
                                        major_version,
                                        ttl,
                                        event_group_id,
                                        client_port: unicast_port,
                                        response,
                                    })
                                {
                                    error!(
                                        "request_queue push_front failed after pop — invariant broken"
                                    );
                                    rejected.reject_with_capacity(CapacityKind::RequestQueue);
                                }
                            }
                            Err(e) => {
                                if response.send(Err(e)).is_err() {
                                    debug!(
                                        "Subscribe (discovery-bind-err): caller dropped the response receiver"
                                    );
                                }
                            }
                        },
                        Some(discovery_socket) => {
                            let target =
                                SocketAddrV4::new(*provider.ip(), protocol::sd::MULTICAST_PORT);
                            let session = self.sd_sessions.next_to(*target.ip());
                            let sd_header = PayloadDefinitions::new_subscription_sd_header(
                                key.service_id,
                                instance_id,
                                major_version,
                                ttl,
                                event_group_id,
                                self.interface,
                                crate::protocol::sd::TransportProtocol::Udp,
                                unicast_port,
                                session.reboot(),
                            );
                            let session_id = u32::from(session.id());
                            // See the SendSD arm: sizing can fail, and a
                            // mis-declared length is worse on the wire than a
                            // reported error.
                            match Message::<PayloadDefinitions>::new_sd(session_id, &sd_header) {
                                Ok(message) => {
                                    debug!("Sending Subscribe {:?} to {}", &message, target);
                                    let send_result = discovery_socket.send(target, message).await;
                                    if response.send(send_result).is_err() {
                                        debug!(
                                            "Subscribe: caller dropped the response receiver (expected for subscribe_no_wait)"
                                        );
                                    }
                                }
                                Err(e) => {
                                    debug!("Subscribe: sizing the SD header failed: {e}");
                                    if response.send(Err(e.into())).is_err() {
                                        debug!(
                                            "Subscribe (size-err path): caller dropped the response receiver"
                                        );
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[allow(clippy::too_many_lines)]
    async fn run_future(mut self, timer: Tm) {
        info!("SOME/IP Client processing loop started");
        // Ages the registry's offers. It lives across iterations, so steady
        // traffic on the other arms cannot keep it from firing.
        let tick = Fuse::terminated();
        pin_mut!(tick);
        loop {
            if tick.is_terminated() && self.service_registry.ticking() {
                tick.set(timer.sleep(TICK).fuse());
            }
            // Scope the `&mut self` destructure + pinned per-iteration
            // futures so all borrows of `self` drop before we call
            // `self.handle_control_message().await` below. `pin_mut!`
            // creates stack-pinned locals that outlive the select
            // macro, so the inner block is required to release those
            // borrows.
            let should_break = {
                let Self {
                    control_receiver,
                    pending_responses,
                    discovery_socket,
                    discovery_unicast_socket,
                    unicast_sockets,
                    update_sender,
                    request_queue,
                    session_tracker,
                    service_registry,
                    e2e,
                    run,
                    ..
                } = &mut self;
                // Build fresh per-iteration futures and fuse them for
                // `select!`'s `FusedFuture + Unpin` bound.
                // `receive_discovery` / `receive_any_unicast` are
                // async fns that are not `Unpin`; the `Timer::sleep`
                // future likewise. Stack-pinning via `pin_mut!`
                // satisfies both.
                //
                // The 125ms idle tick goes through the caller-supplied
                // `Timer` impl. On `client-tokio` builds this is
                // `TokioTimer` (wrapping `tokio::time::sleep`); bare-metal
                // builds plug in their own (e.g. an `embassy_time` shim).
                let control_fut = control_receiver.recv().fuse();
                let sleep_fut = timer.sleep(core::time::Duration::from_millis(125)).fuse();
                let discovery_fut = Self::receive_discovery(discovery_socket).fuse();
                let discovery_unicast_fut =
                    Self::receive_discovery(discovery_unicast_socket).fuse();
                let unicast_fut = Self::receive_any_unicast(unicast_sockets).fuse();
                pin_mut!(
                    control_fut,
                    sleep_fut,
                    discovery_fut,
                    discovery_unicast_fut,
                    unicast_fut
                );

                // `select_biased!` (rather than `select!`) because
                // futures-util's pseudo-random `select!` requires
                // `std`. Top-down arm priority is intentional here:
                // `control_fut` sits first because control messages
                // drive loop lifecycle (shutdown, queue submissions)
                // and dropping them on the floor would deadlock the
                // caller's request path. Beyond control, the order
                // is `sleep_fut → discovery_fut → unicast_fut`; the
                // sleep arm is a 125 ms tick so it can't drive
                // sustained pressure, and discovery (multicast SD)
                // is bursty enough that unicast is not at real risk
                // of starvation in practice. If a future workload
                // proves otherwise, the per-iteration arm-flip
                // pattern used in `socket_manager`'s send/recv
                // select can be lifted here too.
                select_biased! {
                // Receive a control message
                ctrl = control_fut => {
                    if let Some(ctrl) = ctrl {
                        debug!("Received control message: {:?}", ctrl);
                        if let Err(rejected) = request_queue.push_back(ctrl) {
                            // Queue full: notify the rejected message's
                            // oneshot senders with `Error::Capacity` so
                            // callers see a typed overload error rather
                            // than a `RecvError` (which `client::mod`
                            // maps to `Error::Shutdown`, conflating
                            // overload with lifecycle failure).
                            warn!(
                                "request_queue at capacity ({}); rejecting control message with Capacity error",
                                REQUEST_QUEUE_CAP
                            );
                            rejected.reject_with_capacity(CapacityKind::RequestQueue);
                        }
                    } else {
                        // The sender has been dropped, so we should exit
                        *run = false;
                    }
                }
                () = tick.as_mut() => {
                    service_registry.tick(|endpoint, info| {
                        debug!("Registry: offer of 0x{:04X} at {:?} expired", endpoint.service_id, endpoint.endpoint);
                        let _ = update_sender.send_now(ClientUpdate::OfferExpired {
                            endpoint,
                            instance_id: info.instance_id,
                        });
                    });
                }
                () = sleep_fut => {}
                // Receive a discovery message
                discovery = discovery_fut => {
                    trace!("Received discovery message: {:?}", discovery);
                    match discovery {
                        Ok((source, someip_header, sd_header)) => {
                            Self::handle_discovery_datagram(
                                source,
                                TransportKind::Multicast,
                                someip_header,
                                sd_header,
                                session_tracker,
                                service_registry,
                                e2e,
                                update_sender,
                            );
                        }
                        Err(err) => {
                            error!("Error receiving discovery message: {:?}", err);
                            let _ = update_sender.send_now(ClientUpdate::Error(err));
                        }
                    }
                 }
                 // Unicast SD arrives on the interface-IP-bound socket (the
                 // sensor's separate unicast SD session domain).
                 unicast_discovery = discovery_unicast_fut => {
                    trace!("Received unicast discovery message: {:?}", unicast_discovery);
                    match unicast_discovery {
                        Ok((source, someip_header, sd_header)) => {
                            Self::handle_discovery_datagram(
                                source,
                                TransportKind::Unicast,
                                someip_header,
                                sd_header,
                                session_tracker,
                                service_registry,
                                e2e,
                                update_sender,
                            );
                        }
                        Err(err) => {
                            error!("Error receiving unicast discovery message: {:?}", err);
                            let _ = update_sender.send_now(ClientUpdate::Error(err));
                        }
                    }
                 }
                 unicast = unicast_fut => {
                     trace!("Received unicast message: {:?}", unicast);
                     match unicast {
                         Ok(ReceivedMessage { header, payload, source, e2e_status }) => {
                             let error_reply = Error::error_reply(&header, e2e_status);
                             let answers_request = matches!(
                                 header.message_type().message_type(),
                                 MessageType::Response | MessageType::Error
                             );
                             if answers_request
                                 && let Some(sender) = pending_responses.swap_remove(&header.request_id())
                             {
                                 let reply = match (error_reply, e2e_status) {
                                     (Some(error_reply), _) => Err(error_reply),
                                     (None, Some(crate::E2EStatus::Failed(status))) => {
                                         Err(Error::E2eCheckFailed { status })
                                     }
                                     (None, _) => payload,
                                 };
                                 let _ = sender.send(reply);
                                 continue;
                             }
                             let update = match (error_reply, payload) {
                                 (Some(_), payload) => ClientUpdate::ErrorReply {
                                     header,
                                     payload: payload.ok(),
                                     e2e_status,
                                     source,
                                 },
                                 (None, Ok(payload)) => ClientUpdate::Unicast {
                                     message: Message::new(header, payload),
                                     e2e_status,
                                     source,
                                 },
                                 (None, Err(err)) => ClientUpdate::Error(err),
                             };
                             let _ = update_sender.send_now(update);
                         }
                         Err(err) => {
                             let _ = update_sender.send_now(ClientUpdate::Error(err));
                         }
                     }
                 }
                }
                !*run
            };
            if should_break {
                info!("SOME/IP Client processing loop exiting");
                break;
            }
            self.handle_control_message().await;
        }
    }
}

#[cfg(all(test, feature = "client-tokio"))]
mod tests {
    use super::*;
    use crate::protocol::sd::test_support::{TestPayload, empty_sd_header};
    use crate::transport::{OneshotRecv, UnboundedRecv};
    use std::format;
    use tokio::sync::mpsc::Sender;
    use tokio::sync::{mpsc, oneshot};

    type TestControl = ControlMessage<TestPayload, TokioChannels>;

    /// UDP key on `LOCALHOST:port`. The behavioral tests register their
    /// endpoint at `LOCALHOST:5000`, so lookups use `lh_key(_, 5000)` to
    /// hit the same socket key.
    fn lh_key(service: u16, port: u16) -> ServiceEndpointKey {
        ServiceEndpointKey::udp(
            service,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, port)),
        )
    }

    /// Type alias for the fully-spelled `Inner` flavor used throughout
    /// these tests: tokio everything, default `NoE2E`
    /// and `Arc<RwLock<Ipv4Addr>>` handles.
    type TestInner = Inner<
        TestPayload,
        crate::tokio_transport::TokioTimer,
        NoE2E,
        TokioChannels,
        crate::client::bind_dispatch::SpawnerDispatch<
            crate::tokio_transport::TokioTransport,
            TokioSpawner,
            crate::tokio_transport::TokioBufferProvider,
        >,
    >;

    #[test]
    fn test_control_message_constructors() {
        // Each constructor returns (oneshot::Receiver, ControlMessage)
        let (_rx, msg) = TestControl::set_interface(Ipv4Addr::LOCALHOST);
        assert!(matches!(msg, ControlMessage::SetInterface(..)));

        let (_rx, msg) = TestControl::bind_discovery();
        assert!(matches!(msg, ControlMessage::BindDiscovery(..)));

        let (_rx, msg) = TestControl::unbind_discovery();
        assert!(matches!(msg, ControlMessage::UnbindDiscovery(..)));

        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234);
        let sd_header = empty_sd_header();
        let (_rx, msg) = TestControl::send_sd(target, sd_header);
        assert!(matches!(msg, ControlMessage::SendSD(..)));

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (_rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        assert!(matches!(msg, ControlMessage::AddEndpoint(..)));

        let (_rx, msg) = TestControl::remove_endpoint(lh_key(0x1234, 5000));
        assert!(matches!(msg, ControlMessage::RemoveEndpoint(..)));

        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (_send_rx, _resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        assert!(matches!(msg, ControlMessage::SendToService { .. }));

        let (_rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 0);
        assert!(matches!(msg, ControlMessage::Subscribe { .. }));
    }

    /// `reject_with_capacity` must notify every oneshot sender inside a
    /// rejected `ControlMessage` with `Err(Error::Capacity(..))` — for
    /// `SendToService`, _both_ the `send_complete` and `response`
    /// channels. Dropping either channel would let a caller's `.unwrap()`
    /// (or `.expect(...)` inside `PendingResponse::response()`) panic on
    /// the resulting `RecvError`, which is exactly what Copilot flagged.
    #[test]
    fn reject_with_capacity_notifies_every_sender() {
        use crate::transport::OneshotCancelled;
        use futures_util::FutureExt;

        fn expect_capacity<F>(rx: F, label: &str)
        where
            F: core::future::Future<Output = Result<Result<(), Error>, OneshotCancelled>>,
        {
            match rx.now_or_never() {
                Some(Ok(Err(Error::Capacity(s)))) => {
                    assert_eq!(s, CapacityKind::RequestQueue, "{label}")
                }
                other => panic!("{label}: expected Some(Ok(Err(Capacity))), got {other:?}"),
            }
        }

        // Variants carrying a single Result<(), Error> response sender.
        let (rx, msg) = TestControl::set_interface(Ipv4Addr::LOCALHOST);
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "SetInterface");

        let (rx, msg) = TestControl::bind_discovery();
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "BindDiscovery");

        let (rx, msg) = TestControl::unbind_discovery();
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "UnbindDiscovery");

        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234);
        let (rx, msg) = TestControl::send_sd(target, empty_sd_header());
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "SendSD");

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "AddEndpoint");

        let (rx, msg) = TestControl::remove_endpoint(lh_key(0x1234, 5000));
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "RemoveEndpoint");

        let (rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 0);
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(rx.recv(), "Subscribe");

        // SendToService carries two senders — both must be notified so that
        // neither `send_rx.recv().await.unwrap()?` nor `PendingResponse::response()`
        // panics.
        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (send_rx, resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        msg.reject_with_capacity(CapacityKind::RequestQueue);
        expect_capacity(send_rx.recv(), "SendToService.send_complete");
        // resp_rx has type Result<TestPayload, Error> — check it separately
        match resp_rx.recv().now_or_never() {
            Some(Ok(Err(Error::Capacity(s)))) => {
                assert_eq!(s, CapacityKind::RequestQueue, "SendToService.response");
            }
            other => {
                panic!("SendToService.response: expected Some(Ok(Err(Capacity))), got {other:?}")
            }
        }
    }

    #[test]
    fn test_control_message_debug() {
        let (_rx, msg) = TestControl::set_interface(Ipv4Addr::LOCALHOST);
        let s = format!("{msg:?}");
        assert!(s.contains("SetInterface"));

        let (_rx, msg) = TestControl::bind_discovery();
        assert!(!format!("{msg:?}").is_empty());

        let (_rx, msg) = TestControl::unbind_discovery();
        assert!(format!("{msg:?}").contains("UnbindDiscovery"));

        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 1234);
        let sd_header = empty_sd_header();
        let (_rx, msg) = TestControl::send_sd(target, sd_header);
        assert!(format!("{msg:?}").contains("SendSD"));

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (_rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        let s = format!("{msg:?}");
        assert!(s.contains("AddEndpoint"));

        let (_rx, msg) = TestControl::remove_endpoint(lh_key(0x1234, 5000));
        let s = format!("{msg:?}");
        assert!(s.contains("RemoveEndpoint"));

        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (_send_rx, _resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        let s = format!("{msg:?}");
        assert!(s.contains("SendToService"));
        assert!(s.contains("service_id"));
        assert!(s.contains("endpoint"));

        let (_rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 0);
        let s = format!("{msg:?}");
        assert!(s.contains("Subscribe"));
        assert!(s.contains("service_id"));
        assert!(s.contains("event_group_id"));
    }

    /// Build an [`Inner`] without spawning the run loop, for direct
    /// unit-testing of state-mutating methods.
    fn make_inner_for_test() -> TestInner {
        let (_control_sender, control_receiver) =
            TokioChannels::bounded::<ControlMessage<TestPayload, TokioChannels>, 4>();
        let (update_sender, _update_receiver) =
            TokioChannels::unbounded::<ClientUpdate<TestPayload>>();
        Inner {
            control_receiver,
            request_queue: Deque::new(),
            pending_responses: FnvIndexMap::new(),
            update_sender,
            interface: Ipv4Addr::LOCALHOST,
            discovery_socket: None,
            discovery_unicast_socket: None,
            unicast_sockets: FnvIndexMap::new(),
            session_tracker: SessionTracker::default(),
            service_registry: ServiceRegistry::default(),
            run: true,
            client_id: 0x1234,
            session_counter: 1,
            sd_sessions: SdSessions::new(),
            e2e: NoE2E,
            multicast_loopback: false,
            dispatch: crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            phantom: core::marker::PhantomData,
        }
    }

    #[tokio::test]
    async fn bind_unicast_returns_capacity_error_when_map_full() {
        let mut inner = make_inner_for_test();

        // Fill unicast_sockets to capacity using ephemeral binds (port 0).
        // Each call with port=0 creates a fresh socket on a distinct OS-chosen
        // port, so the cap is what gates — not duplicate-key collapse.
        for _ in 0..UNICAST_SOCKETS_CAP {
            let bound = inner
                .bind_unicast(0)
                .await
                .expect("ephemeral bind below cap should succeed");
            assert_ne!(bound, 0, "OS should assign a non-zero ephemeral port");
        }
        assert_eq!(inner.unicast_sockets.len(), UNICAST_SOCKETS_CAP);

        // The next bind must fail with Error::Capacity and must NOT bind a
        // socket (pre-bind capacity check).
        let err = inner
            .bind_unicast(0)
            .await
            .expect_err("bind past cap should fail");
        match err {
            Error::Capacity(name) => assert_eq!(name, CapacityKind::UnicastSockets),
            other => panic!("expected Error::Capacity, got {other:?}"),
        }
        assert_eq!(
            inner.unicast_sockets.len(),
            UNICAST_SOCKETS_CAP,
            "map should remain at capacity, not bind-then-drop a new socket"
        );
    }

    /// Happy path: with room in `pending_responses`, the helper tracks
    /// the entry and does NOT signal the caller — the sender stays
    /// alive so a future unicast reply can resolve it.
    #[tokio::test]
    async fn track_or_reject_pending_response_inserts_when_room_available() {
        use futures_util::FutureExt;
        let mut inner = make_inner_for_test();
        let (tx, rx) = oneshot::channel::<Result<TestPayload, Error>>();

        inner.track_or_reject_pending_response(0xDEAD_BEEF, tx);

        assert_eq!(inner.pending_responses.len(), 1);
        assert!(
            inner.pending_responses.contains_key(&0xDEAD_BEEF),
            "entry should be keyed by the provided request_id",
        );
        // Receiver is still waiting — helper did NOT pre-emptively
        // resolve it with a capacity error on the happy path.
        assert!(
            rx.now_or_never().is_none(),
            "receiver must still be pending when the insert succeeds",
        );
    }

    /// Regression guard against cb1d0d1: without explicit rejection,
    /// the dropped Sender would cause `PendingResponse::response()` to
    /// panic on `RecvError` rather than returning a clean
    /// `Err(Error::Capacity(CapacityKind::PendingResponses))`. Exercises the
    /// overflow branch in `track_or_reject_pending_response`, which is
    /// the same branch the `SendToService` run-loop arm now delegates
    /// to.
    #[tokio::test]
    async fn track_or_reject_pending_response_rejects_on_saturation() {
        let mut inner = make_inner_for_test();

        // Fill the map to capacity with dummy oneshot senders. The
        // receivers are stashed to keep each channel open for the
        // remainder of the test — on `tokio::sync::oneshot`, dropping
        // the receiver does not drop the sender; it flips the sender
        // into a state where `send()` fails with the value returned.
        // The stash is what lets us later observe `sender.send(...)`
        // succeeding against a still-open channel when the overflow
        // case completes the displaced sender with a capacity error.
        let mut stashed: std::vec::Vec<oneshot::Receiver<Result<TestPayload, Error>>> =
            std::vec::Vec::with_capacity(PENDING_RESPONSES_CAP);
        for i in 0..PENDING_RESPONSES_CAP {
            let (tx, rx) = oneshot::channel::<Result<TestPayload, Error>>();
            inner
                .pending_responses
                .insert(
                    u32::try_from(i).expect("PENDING_RESPONSES_CAP fits in u32"),
                    tx,
                )
                .expect("filling under cap must succeed");
            stashed.push(rx);
        }
        assert_eq!(inner.pending_responses.len(), PENDING_RESPONSES_CAP);

        // One more entry — map is full, the helper must recover the
        // sender from the failed insert and deliver an explicit
        // capacity error on it.
        let (overflow_tx, overflow_rx) = oneshot::channel::<Result<TestPayload, Error>>();
        let overflow_key: u32 = 0xFFFF_FFFE;
        inner.track_or_reject_pending_response(overflow_key, overflow_tx);

        // Map size unchanged — the overflow attempt was rejected, not
        // silently dropping an existing entry.
        assert_eq!(
            inner.pending_responses.len(),
            PENDING_RESPONSES_CAP,
            "overflow must not evict existing entries",
        );
        assert!(
            !inner.pending_responses.contains_key(&overflow_key),
            "overflowed key must not be in the map",
        );

        // The caller's receiver resolves to Err(Capacity), not a
        // panicking RecvError — this is the invariant cb1d0d1 fixes.
        let result = overflow_rx
            .await
            .expect("receiver should get the explicit Err, not RecvError from dropped Sender");
        match result {
            Err(Error::Capacity(tag)) => assert_eq!(tag, CapacityKind::PendingResponses),
            other => panic!("expected Err(Error::Capacity(\"pending_responses\")), got {other:?}"),
        }
    }

    /// If a `request_id` is reused while an older pending entry is still
    /// live (e.g. `session_counter` wrap-around), `insert` returns
    /// `Ok(Some(old_sender))`. Without handling that case, the displaced
    /// sender is dropped and the caller awaiting the original request
    /// hits `RecvError` (which `PendingResponse::response()` treats as a
    /// fatal panic). This test guards against that: the displaced
    /// sender must be completed with
    /// `Err(Error::Capacity(CapacityKind::PendingResponses))` so the original
    /// caller gets a clean `Result` instead of a panicking `RecvError`.
    #[tokio::test]
    async fn track_or_reject_pending_response_completes_displaced_sender() {
        use futures_util::FutureExt;

        let mut inner = make_inner_for_test();
        let key: u32 = 0xCAFE_F00D;

        // First tracking: the sender lives in the map.
        let (first_tx, first_rx) = oneshot::channel::<Result<TestPayload, Error>>();
        inner.track_or_reject_pending_response(key, first_tx);
        assert_eq!(inner.pending_responses.len(), 1);

        // Second tracking with the same key: displaces the first sender.
        let (second_tx, second_rx) = oneshot::channel::<Result<TestPayload, Error>>();
        inner.track_or_reject_pending_response(key, second_tx);

        // Map still has one entry — the second one replaced the first.
        assert_eq!(inner.pending_responses.len(), 1);
        assert!(inner.pending_responses.contains_key(&key));

        // The original caller's receiver resolves to Err(Capacity) — not
        // a dropped-sender RecvError.
        let displaced_result = first_rx.await.expect(
            "displaced sender must be completed with a real Err, \
             not dropped (which would produce RecvError)",
        );
        match displaced_result {
            Err(Error::Capacity(tag)) => assert_eq!(tag, CapacityKind::PendingResponses),
            other => {
                panic!("expected Err(Error::Capacity(\\\"pending_responses\\\")), got {other:?}")
            }
        }

        // The new sender is still live and pending.
        assert!(
            second_rx.now_or_never().is_none(),
            "replacement sender must still be pending in the map",
        );
    }

    /// Sibling to `client_new_with_spawner_routes_socket_spawns_through_it`
    /// in `mod.rs`, which covers the `bind_discovery` path. This one
    /// covers `bind_unicast`: each successful ephemeral unicast bind
    /// must submit exactly one future through the injected `Spawner`.
    /// Without this test, a future refactor could silently revert the
    /// unicast bind path to direct `tokio::spawn` and only the
    /// discovery path's test would fail to catch it.
    #[tokio::test]
    async fn bind_unicast_routes_through_injected_spawner() {
        use core::sync::atomic::{AtomicUsize, Ordering};

        #[derive(Clone)]
        struct CountingSpawner {
            count: Arc<AtomicUsize>,
        }

        impl crate::transport::Spawner for CountingSpawner {
            fn spawn(&self, future: impl core::future::Future<Output = ()> + Send + 'static) {
                self.count.fetch_add(1, Ordering::SeqCst);
                // Delegate so the socket loop actually runs — matters
                // if the caller later issues a send that awaits the
                // loop's oneshot ack. For the pure-spawn-count
                // assertion below it would also work to drop the
                // future; we delegate to keep the Inner in a healthy
                // state in case assertion ordering changes.
                drop(tokio::spawn(future));
            }
        }

        let count = Arc::new(AtomicUsize::new(0));
        let spawner = CountingSpawner {
            count: Arc::clone(&count),
        };

        // Build Inner directly with the counting spawner — same pattern
        // as `make_inner_for_test`, but parameterized on S.
        let (_control_sender, control_receiver) = mpsc::channel(4);
        let (update_sender, _update_receiver) = mpsc::unbounded_channel();
        let mut inner: Inner<
            TestPayload,
            TokioTimer,
            NoE2E,
            TokioChannels,
            crate::client::bind_dispatch::SpawnerDispatch<
                TokioTransport,
                CountingSpawner,
                TokioBufferProvider,
            >,
        > = Inner {
            control_receiver,
            request_queue: Deque::new(),
            pending_responses: FnvIndexMap::new(),
            update_sender,
            interface: Ipv4Addr::LOCALHOST,
            discovery_socket: None,
            discovery_unicast_socket: None,
            unicast_sockets: FnvIndexMap::new(),
            session_tracker: SessionTracker::default(),
            service_registry: ServiceRegistry::default(),
            run: true,
            client_id: 0x1234,
            session_counter: 1,
            sd_sessions: SdSessions::new(),
            e2e: NoE2E,
            multicast_loopback: false,
            dispatch: crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            phantom: core::marker::PhantomData,
        };

        // Three ephemeral binds → three distinct socket loops spawned.
        for i in 0..3 {
            let bound = inner
                .bind_unicast(0)
                .await
                .expect("ephemeral bind should succeed");
            assert_ne!(bound, 0, "iteration {i}: OS should assign a port");
        }

        assert_eq!(
            count.load(Ordering::SeqCst),
            3,
            "expected exactly three spawns (one per bind_unicast call), got {}",
            count.load(Ordering::SeqCst)
        );
    }

    #[tokio::test]
    async fn test_inner_build_and_shutdown() {
        let (control_sender, mut update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);
        // Drop control sender to trigger loop exit
        drop(control_sender);
        // The update receiver should eventually return None when the inner loop exits
        let result = tokio::time::timeout(
            std::time::Duration::from_secs(2),
            UnboundedRecv::recv(&mut update_receiver),
        )
        .await;
        assert!(result.is_ok());
        assert!(result.unwrap().is_none());
    }

    /// Helper: verify inner loop is still alive by sending an `AddEndpoint` and
    /// checking that a response arrives within 2 seconds.
    async fn assert_inner_alive(
        control_sender: &Sender<ControlMessage<TestPayload, TokioChannels>>,
    ) {
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9999);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0xFFFE, SocketAddr::V4(addr)),
            0xFFFE,
            0,
        );
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out — inner loop appears dead")
            .expect("Oneshot closed — inner loop appears dead");
        assert!(result.is_ok());
    }

    // -- Dropped-receiver robustness tests --
    // These verify that dropping the oneshot receiver before the inner loop
    // sends its response does NOT kill the processing loop (the `warn!`
    // paths that replaced `self.run = false`).

    #[tokio::test]
    async fn test_dropped_receiver_bind_discovery_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::bind_discovery();
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_dropped_receiver_unbind_discovery_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::unbind_discovery();
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_dropped_receiver_set_interface_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // SetInterface(LOCALHOST) on a fresh inner goes straight to
        // bind_discovery + send response (interface already matches).
        let (rx, msg) = TestControl::set_interface(Ipv4Addr::LOCALHOST);
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_dropped_receiver_send_sd_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Bind discovery first so the SendSD path has a socket to use
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Send SD with a dropped receiver
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 30490);
        let sd_header = empty_sd_header();
        let (rx, msg) = TestControl::send_sd(target, sd_header);
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    // -- Request queue test --
    // Verifies that when a new control message arrives while a multi-step
    // operation (SetInterface) is mid-way through processing, the new message
    // is queued and both complete successfully.

    #[tokio::test]
    async fn test_queued_messages_all_complete() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Bind discovery so SetInterface will take the multi-step path:
        // iteration 1: unbind discovery, re-queue SetInterface
        // iteration 2: interface matches, bind discovery, send response
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Queue both messages into the channel buffer before the inner loop
        // processes either. mpsc sends on a non-full buffer complete without
        // yielding, so both land before the spawned task runs.
        //
        // 1) SetInterface(LOCALHOST) — will unbind discovery, re-queue itself
        // 2) AddEndpoint — queued behind SetInterface, processed after it
        let (rx_set, msg_set) = TestControl::set_interface(Ipv4Addr::LOCALHOST);
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 9999);
        let (rx_add, msg_add) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg_set).await.unwrap();
        control_sender.send(msg_add).await.unwrap();

        // Both should complete successfully
        let set_result = tokio::time::timeout(std::time::Duration::from_secs(3), rx_set.recv())
            .await
            .expect("Timed out waiting for SetInterface")
            .expect("SetInterface oneshot closed");
        assert!(set_result.is_ok());

        let add_result = tokio::time::timeout(std::time::Duration::from_secs(3), rx_add.recv())
            .await
            .expect("Timed out waiting for AddEndpoint")
            .expect("AddEndpoint oneshot closed");
        assert!(add_result.is_ok());

        // Verify inner loop is still alive
        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_send_to_service_constructor_returns_two_receivers() {
        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (send_rx, resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);

        // Extract the senders from the control message
        if let ControlMessage::SendToService {
            send_complete,
            response,
            ..
        } = msg
        {
            // Both channels are independent — sending on one doesn't affect the other
            send_complete.send(Ok(())).unwrap();
            assert!(send_rx.recv().await.unwrap().is_ok());

            let payload = TestPayload {
                header: empty_sd_header(),
            };
            response.send(Ok(payload.clone())).unwrap();
            assert_eq!(resp_rx.recv().await.unwrap().unwrap(), payload);
        } else {
            panic!("expected SendToService variant");
        }
    }

    #[tokio::test]
    async fn test_dropped_receiver_add_endpoint_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_dropped_receiver_remove_endpoint_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::remove_endpoint(lh_key(0x1234, 5000));
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_dropped_receiver_send_to_service_send_complete_continues() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Add an endpoint first so SendToService doesn't fail with ServiceNotFound
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Send SendToService with the send_complete receiver dropped
        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (send_rx, _resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        drop(send_rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_bind_discovery_with_loopback() {
        // Spawn inner with multicast_loopback=true so bind_discovery exercises
        // the loopback-enabled branch of SocketManager::bind_discovery.
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            true,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_bind_discovery_idempotent() {
        // Binding discovery twice should succeed (early return on already-bound)
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Second bind should also succeed (idempotent path)
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn test_send_sd_auto_binds_discovery() {
        // SendSD without a bound discovery socket should auto-bind and succeed
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 30490);
        let sd_header = empty_sd_header();
        let (rx, msg) = TestControl::send_sd(target, sd_header);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out waiting for SendSD")
            .expect("SendSD oneshot closed");
        assert!(result.is_ok());
    }

    #[tokio::test]
    async fn test_send_to_service_auto_binds_unicast() {
        // SendToService with no unicast sockets should auto-bind ephemeral
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (send_rx, _resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), send_rx.recv())
            .await
            .expect("Timed out waiting for SendToService")
            .expect("SendToService oneshot closed");
        assert!(result.is_ok(), "send should succeed: {result:?}");
    }

    #[tokio::test]
    async fn test_subscribe_with_endpoint_sends_sd() {
        // Subscribe with a known endpoint and bound discovery should send the SD message
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Bind discovery first
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Add endpoint
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Subscribe
        let (rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 0);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out waiting for Subscribe")
            .expect("Subscribe oneshot closed");
        assert!(result.is_ok(), "subscribe should succeed: {result:?}");
    }

    #[tokio::test]
    async fn test_subscribe_auto_binds_discovery() {
        // Subscribe without discovery bound should auto-bind and succeed
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Add endpoint but do NOT bind discovery
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Subscribe should auto-bind discovery
        let (rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 0);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out waiting for Subscribe")
            .expect("Subscribe oneshot closed");
        assert!(result.is_ok(), "subscribe should auto-bind: {result:?}");
    }

    #[tokio::test]
    async fn test_subscribe_unknown_service_returns_error() {
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::subscribe(lh_key(0xFFFF, 5000), 1, 3, 0x01, 0);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out")
            .expect("oneshot closed");
        assert!(matches!(result, Err(Error::ServiceNotFound)));
    }

    #[tokio::test]
    async fn test_send_to_service_reuses_existing_unicast_socket() {
        // When a unicast socket already exists, SendToService should reuse it
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // First send auto-binds unicast
        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (send_rx, _resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        control_sender.send(msg).await.unwrap();
        send_rx.recv().await.unwrap().unwrap();

        // Second send reuses the existing socket (no auto-bind needed)
        let message = Message::<TestPayload>::new_sd(1, &empty_sd_header())
            .expect("in-tree SdHeader sizing is infallible");
        let (send_rx, _resp_rx, msg) = TestControl::send_to_service(lh_key(0x1234, 5000), message);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), send_rx.recv())
            .await
            .expect("Timed out")
            .expect("oneshot closed");
        assert!(
            result.is_ok(),
            "second send should reuse socket: {result:?}"
        );
    }

    #[tokio::test]
    async fn test_dropped_receiver_subscribe_service_not_found_continues() {
        // Subscribe with no endpoint → ServiceNotFound response is dropped
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let (rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 0);
        drop(rx);
        control_sender.send(msg).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(500)).await;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_set_interface_changes_interface() {
        // SetInterface to a different address exercises the interface!=current path
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Change to a different loopback-range address (127.0.0.2).
        // Binding discovery on 127.0.0.2 should succeed on most systems.
        let (rx, msg) = TestControl::set_interface(Ipv4Addr::new(127, 0, 0, 2));
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("Timed out waiting for SetInterface")
            .expect("SetInterface oneshot closed");
        // The result may be Ok or Err depending on whether 127.0.0.2 is bindable,
        // but the important thing is that the inner loop didn't panic or deadlock.
        let _ = result;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_set_interface_with_discovery_bound_changes_interface() {
        // SetInterface when discovery is already bound: unbind → change → rebind
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Bind discovery on LOCALHOST first
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Change to 127.0.0.2 — this takes the multi-step path:
        // 1. unbind discovery, re-queue
        // 2. interface != 127.0.0.2, set_interface, re-queue
        // 3. interface == 127.0.0.2, bind discovery
        let (rx, msg) = TestControl::set_interface(Ipv4Addr::new(127, 0, 0, 2));
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(3), rx.recv())
            .await
            .expect("Timed out waiting for SetInterface")
            .expect("SetInterface oneshot closed");
        let _ = result;

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_subscribe_specific_port_reuse() {
        // Subscribe twice with the same specific client_port exercises the
        // bind_unicast port-reuse path (port != 0 && already bound).
        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        // Add endpoint and bind discovery
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // First subscribe with specific port — binds the port
        let (rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x01, 44444);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out")
            .expect("oneshot closed");
        assert!(result.is_ok(), "first subscribe should succeed: {result:?}");

        // Second subscribe with the same port — reuses the existing socket
        let (rx, msg) = TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, 0x02, 44444);
        control_sender.send(msg).await.unwrap();
        let result = tokio::time::timeout(std::time::Duration::from_secs(2), rx.recv())
            .await
            .expect("Timed out")
            .expect("oneshot closed");
        assert!(
            result.is_ok(),
            "second subscribe should reuse port: {result:?}"
        );
    }

    /// A burst of Subscribes must complete while the SD socket's inbound
    /// channel is saturated. Each Subscribe is sent on the discovery socket
    /// and the run loop awaits that send, while the run loop is also the only
    /// reader of the discovery socket's inbound channel. If the socket loop
    /// stops servicing sends once that channel fills, the first Subscribe
    /// after an SD burst hangs the run loop for good.
    ///
    /// The SD burst lands before the run loop starts so the channel is
    /// deterministically full when the first Subscribe is handled.
    #[tokio::test]
    async fn subscribe_burst_completes_while_sd_inbound_is_saturated() {
        const SD_BURST: u32 = 48;
        const SUBSCRIBES: u16 = 24;

        let (control_sender, control_receiver) = mpsc::channel(4);
        let (update_sender, _update_receiver) = mpsc::unbounded_channel();
        let e2e = NoE2E;
        let mut inner: TestInner = Inner {
            control_receiver,
            request_queue: Deque::new(),
            pending_responses: FnvIndexMap::new(),
            update_sender,
            interface: Ipv4Addr::LOCALHOST,
            discovery_socket: None,
            discovery_unicast_socket: None,
            unicast_sockets: FnvIndexMap::new(),
            session_tracker: SessionTracker::default(),
            service_registry: ServiceRegistry::default(),
            run: true,
            client_id: 0x1234,
            session_counter: 1,
            sd_sessions: SdSessions::new(),
            e2e,
            multicast_loopback: false,
            dispatch: crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            phantom: core::marker::PhantomData,
        };

        // An ephemeral socket stands in for the SD socket so the test does
        // not contend for the fixed SD port with the rest of the suite.
        let discovery = SocketManager::bind(0, e2e).await.unwrap();
        let discovery_addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, discovery.port());
        inner.discovery_socket = Some(discovery);
        // One unicast socket shared by every Subscribe, so the burst is not
        // capped by the unicast-socket limit.
        let client_port = inner.bind_unicast(0).await.unwrap();

        let offerer = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let mut wire = std::vec![0u8; 128];
        for session in 1..=SD_BURST {
            use automotive_wire_codec::Encode;
            let msg = Message::<TestPayload>::new_sd(session, &empty_sd_header())
                .expect("in-tree SdHeader sizing is infallible");
            let n = msg.encode(&mut wire.as_mut_slice()).unwrap();
            offerer.send_to(&wire[..n], discovery_addr).await.unwrap();
        }
        // Let the discovery socket loop fill its inbound channel.
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;

        // Queue the endpoint and the first Subscribes before the run loop
        // starts: it handles control ahead of discovery, so it reaches the
        // first Subscribe without draining a single SD datagram.
        let addr = SocketAddrV4::new(Ipv4Addr::LOCALHOST, 5000);
        let (endpoint_rx, msg) = TestControl::add_endpoint(
            ServiceEndpointKey::udp(0x1234, SocketAddr::V4(addr)),
            0x0001,
            0,
        );
        control_sender.send(msg).await.unwrap();
        let mut subscribes = (1..=SUBSCRIBES).map(|event_group| {
            TestControl::subscribe(lh_key(0x1234, 5000), 1, 3, event_group, client_port)
        });
        let mut responses = std::vec::Vec::new();
        while control_sender.capacity() > 0 {
            let (rx, msg) = subscribes.next().unwrap();
            control_sender.send(msg).await.unwrap();
            responses.push(rx);
        }
        let _run_handle = tokio::spawn(inner.run_future(TokioTimer));

        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            for (rx, msg) in subscribes {
                control_sender.send(msg).await.unwrap();
                responses.push(rx);
            }
            endpoint_rx.recv().await.unwrap().unwrap();
            for rx in responses {
                rx.recv().await.unwrap().unwrap();
            }
        })
        .await
        .expect("Subscribe burst stalled behind a saturated SD socket (run loop deadlock)");

        assert_inner_alive(&control_sender).await;
    }

    #[tokio::test]
    async fn test_sd_session_id_persists_across_rebind() {
        // Verify that unbind_discovery + bind_discovery carries the session counter
        // forward rather than resetting it to 1, which would send a false reboot signal.
        use crate::protocol::MessageView;
        use std::vec;
        use tokio::net::UdpSocket;

        let (control_sender, _update_receiver, run_fut) = TestInner::build(
            Ipv4Addr::LOCALHOST,
            NoE2E,
            false,
            crate::client::bind_dispatch::SpawnerDispatch {
                factory: TokioTransport,
                spawner: TokioSpawner,
                buffer_provider: TokioBufferProvider::new(),
            },
            TokioTimer,
        );
        let _run_handle = tokio::spawn(run_fut);

        let raw = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let target = SocketAddrV4::new(Ipv4Addr::LOCALHOST, raw.local_addr().unwrap().port());

        // Bind and send one SD message to advance the session counter.
        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        let (rx, msg) = TestControl::send_sd(target, empty_sd_header());
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        let mut buf = vec![0u8; 1400];
        let (len, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), raw.recv_from(&mut buf))
                .await
                .expect("timed out waiting for first SD message")
                .unwrap();
        let first = MessageView::parse(&buf[..len]).unwrap();
        let session_id_before = (first.header().request_id() & 0xFFFF) as u16;
        let reboot_flag_before = first.sd_header().unwrap().flags().reboot();
        assert!(session_id_before >= 1, "session_id must never be 0");

        // Unbind, then rebind.
        let (rx, msg) = TestControl::unbind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        let (rx, msg) = TestControl::bind_discovery();
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        // Send a second SD message and verify both session counter and reboot flag persisted.
        let (rx, msg) = TestControl::send_sd(target, empty_sd_header());
        control_sender.send(msg).await.unwrap();
        rx.recv().await.unwrap().unwrap();

        let (len, _) =
            tokio::time::timeout(std::time::Duration::from_secs(2), raw.recv_from(&mut buf))
                .await
                .expect("timed out waiting for second SD message")
                .unwrap();
        let second = MessageView::parse(&buf[..len]).unwrap();
        let session_id_after = (second.header().request_id() & 0xFFFF) as u16;
        let reboot_flag_after = second.sd_header().unwrap().flags().reboot();

        assert!(
            session_id_after > session_id_before,
            "session_id should continue after rebind (before={session_id_before}, after={session_id_after})"
        );
        assert_eq!(
            reboot_flag_after, reboot_flag_before,
            "reboot_flag should be preserved across rebind"
        );
    }

    /// Every datagram a [`RecordingSocket`] sent, with its target.
    type Sent = Arc<std::sync::Mutex<std::vec::Vec<(SocketAddrV4, std::vec::Vec<u8>)>>>;

    /// Records what it sends; receives nothing.
    struct RecordingSocket {
        addr: SocketAddrV4,
        sent: Sent,
    }

    impl crate::transport::TransportSocket for RecordingSocket {
        type SendFuture<'a> = core::future::Ready<Result<(), crate::transport::TransportError>>;
        type RecvFuture<'a> = core::future::Pending<
            Result<crate::transport::ReceivedDatagram, crate::transport::TransportError>,
        >;

        fn send_to<'a>(&'a self, buf: &'a [u8], target: SocketAddrV4) -> Self::SendFuture<'a> {
            self.sent.lock().unwrap().push((target, buf.to_vec()));
            core::future::ready(Ok(()))
        }
        fn recv_from<'a>(&'a self, _buf: &'a mut [u8]) -> Self::RecvFuture<'a> {
            core::future::pending()
        }
        fn local_addr(&self) -> Result<SocketAddrV4, crate::transport::TransportError> {
            Ok(self.addr)
        }
        fn join_multicast_v4(
            &self,
            _group: Ipv4Addr,
            _iface: Ipv4Addr,
        ) -> Result<(), crate::transport::TransportError> {
            Ok(())
        }
        fn leave_multicast_v4(
            &self,
            _group: Ipv4Addr,
            _iface: Ipv4Addr,
        ) -> Result<(), crate::transport::TransportError> {
            Ok(())
        }
    }

    struct RecordingFactory(Sent);

    impl crate::transport::TransportFactory for RecordingFactory {
        type Socket = RecordingSocket;
        type BindFuture<'a> =
            core::future::Ready<Result<RecordingSocket, crate::transport::TransportError>>;

        fn bind<'a>(
            &'a self,
            addr: SocketAddrV4,
            _options: &'a crate::transport::SocketOptions,
        ) -> Self::BindFuture<'a> {
            core::future::ready(Ok(RecordingSocket {
                addr,
                sent: Arc::clone(&self.0),
            }))
        }
    }

    #[tokio::test]
    async fn sd_messages_to_a_peer_are_numbered_apart_from_multicast_ones() {
        let sent = Sent::default();
        let (control_sender, _update_receiver, run_fut) =
            Inner::<TestPayload, TokioTimer, NoE2E, TokioChannels, _>::build(
                Ipv4Addr::LOCALHOST,
                NoE2E,
                false,
                crate::client::bind_dispatch::SpawnerDispatch {
                    factory: RecordingFactory(Arc::clone(&sent)),
                    spawner: TokioSpawner,
                    buffer_provider: TokioBufferProvider::new(),
                },
                TokioTimer,
            );
        let _run_handle = tokio::spawn(run_fut);
        let group = SocketAddrV4::new(
            crate::protocol::sd::MULTICAST_IP,
            crate::protocol::sd::MULTICAST_PORT,
        );
        let peer = SocketAddrV4::new(Ipv4Addr::new(192, 168, 1, 10), 30490);

        for target in [group, peer, group, peer, group] {
            let (rx, msg) = TestControl::send_sd(target, empty_sd_header());
            control_sender.send(msg).await.unwrap();
            rx.recv().await.unwrap().unwrap();
        }

        let sessions: std::vec::Vec<_> = sent
            .lock()
            .unwrap()
            .iter()
            .map(|(to, d)| (*to, u16::from_be_bytes([d[10], d[11]])))
            .collect();
        assert_eq!(
            sessions,
            [(group, 1), (peer, 1), (group, 2), (peer, 2), (group, 3)]
        );
    }

    #[derive(Clone, Default)]
    struct CountingE2E(Arc<core::sync::atomic::AtomicUsize>);

    impl CountingE2E {
        fn resets(&self) -> usize {
            self.0.load(core::sync::atomic::Ordering::SeqCst)
        }
    }

    impl crate::E2EHandle for CountingE2E {
        fn check<'a>(
            &self,
            _source: core::net::IpAddr,
            _message_id: crate::protocol::MessageId,
            _payload: &'a [u8],
            _upper_header: [u8; 8],
        ) -> Option<crate::E2ECheck<'a>> {
            None
        }

        fn protect<'b>(
            &self,
            _message_id: crate::protocol::MessageId,
            _buf: &'b mut [u8],
            _payload_len: usize,
            _upper_header: [u8; 8],
        ) -> Option<Result<&'b [u8], crate::E2EProtectError>> {
            None
        }

        fn reset_source(&self, _source: core::net::IpAddr) {
            self.0.fetch_add(1, core::sync::atomic::Ordering::SeqCst);
        }
    }

    #[test]
    fn a_sender_reboot_resets_its_e2e_state_once() {
        use crate::Encode;
        use crate::RawPayload;
        use crate::protocol::sd::{self, Entry, Options, OptionsCount, ServiceEntry};
        use core::net::{IpAddr, Ipv4Addr, SocketAddr};

        type CountingInner = Inner<
            RawPayload,
            TokioTimer,
            CountingE2E,
            TokioChannels,
            crate::client::bind_dispatch::SpawnerDispatch<
                TokioTransport,
                TokioSpawner,
                TokioBufferProvider,
            >,
        >;

        const DEVICE: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 10);

        fn offer(reboot: sd::RebootFlag) -> crate::VecSdHeader {
            crate::VecSdHeader {
                flags: sd::Flags::new_sd(reboot),
                entries: std::vec![Entry::OfferService(ServiceEntry {
                    index_first_options_run: 0,
                    index_second_options_run: 0,
                    options_count: OptionsCount::new(1, 0),
                    service_id: 0x1234,
                    instance_id: 1,
                    major_version: 1,
                    ttl: 3,
                    minor_version: 0,
                })],
                options: std::vec![Options::IpV4Endpoint {
                    ip: DEVICE,
                    protocol: sd::TransportProtocol::Udp,
                    port: 30_509,
                }],
            }
        }

        let hook = CountingE2E::default();
        let mut session_tracker = SessionTracker::default();
        let mut service_registry = ServiceRegistry::default();
        let (update_sender, _update_receiver) =
            TokioChannels::unbounded::<ClientUpdate<RawPayload>>();
        let mut deliver = |session: u32, reboot: sd::RebootFlag| {
            let sd_header = offer(reboot);
            let someip_header =
                protocol::Header::new_sd(session, sd_header.encoded_size().unwrap());
            CountingInner::handle_discovery_datagram(
                SocketAddr::new(IpAddr::V4(DEVICE), sd::MULTICAST_PORT),
                TransportKind::Multicast,
                someip_header,
                sd_header,
                &mut session_tracker,
                &mut service_registry,
                &hook,
                &update_sender,
            );
        };

        deliver(1, sd::RebootFlag::RecentlyRebooted);
        deliver(2, sd::RebootFlag::Continuous);
        deliver(3, sd::RebootFlag::Continuous);
        assert_eq!(hook.resets(), 0, "ordinary SD traffic does not reset");
        deliver(1, sd::RebootFlag::RecentlyRebooted);
        assert_eq!(hook.resets(), 1, "one detected reboot resets once");
    }

    type RawInner = Inner<
        crate::RawPayload,
        TokioTimer,
        NoE2E,
        TokioChannels,
        crate::client::bind_dispatch::SpawnerDispatch<
            TokioTransport,
            TokioSpawner,
            TokioBufferProvider,
        >,
    >;

    /// The registry after `handle_discovery_datagram` handles `messages`, each
    /// an SD header and the address it came from, in order.
    fn registry_after(
        messages: std::vec::Vec<(core::net::Ipv4Addr, crate::VecSdHeader)>,
    ) -> ServiceRegistry {
        use crate::Encode;
        let mut session_tracker = SessionTracker::default();
        let mut registry = ServiceRegistry::default();
        let e2e = NoE2E;
        let (update_sender, _updates) =
            TokioChannels::unbounded::<ClientUpdate<crate::RawPayload>>();
        for (session, (source, sd_header)) in (1..).zip(messages) {
            let someip_header =
                protocol::Header::new_sd(session, sd_header.encoded_size().unwrap());
            RawInner::handle_discovery_datagram(
                SocketAddr::new(source.into(), crate::protocol::sd::MULTICAST_PORT),
                TransportKind::Multicast,
                someip_header,
                sd_header,
                &mut session_tracker,
                &mut registry,
                &e2e,
                &update_sender,
            );
        }
        registry
    }

    /// An SD header holding one Offer of service 0x1234 instance 1 at
    /// `major_version`, or a stop offer when `ttl` is 0, that references all
    /// of `options`.
    fn offer_message(
        major_version: u8,
        ttl: u32,
        options: std::vec::Vec<crate::protocol::sd::Options>,
    ) -> crate::VecSdHeader {
        use crate::protocol::sd::{Entry, Flags, OptionsCount, RebootFlag, ServiceEntry};
        let entry = ServiceEntry {
            index_first_options_run: 0,
            index_second_options_run: 0,
            options_count: OptionsCount::new(u8::try_from(options.len()).unwrap(), 0),
            service_id: 0x1234,
            instance_id: 1,
            major_version,
            ttl,
            minor_version: 0,
        };
        crate::VecSdHeader {
            flags: Flags::new_sd(RebootFlag::RecentlyRebooted),
            entries: std::vec![if ttl == 0 {
                Entry::StopOfferService(entry)
            } else {
                Entry::OfferService(entry)
            }],
            options,
        }
    }

    fn endpoint_option(
        protocol: crate::protocol::sd::TransportProtocol,
        ip: core::net::Ipv4Addr,
        port: u16,
    ) -> crate::protocol::sd::Options {
        crate::protocol::sd::Options::IpV4Endpoint { ip, protocol, port }
    }

    fn endpoint_key(
        protocol: crate::protocol::sd::TransportProtocol,
        ip: core::net::Ipv4Addr,
        port: u16,
    ) -> ServiceEndpointKey {
        ServiceEndpointKey::new(
            0x1234,
            crate::NetEndpoint::new(
                SocketAddr::V4(core::net::SocketAddrV4::new(ip, port)),
                protocol,
            ),
        )
    }

    const DEVICE_A: core::net::Ipv4Addr = core::net::Ipv4Addr::new(127, 0, 0, 10);
    const DEVICE_B: core::net::Ipv4Addr = core::net::Ipv4Addr::new(127, 0, 0, 11);
    const DEVICE_A_SERVICES: core::net::Ipv4Addr = core::net::Ipv4Addr::new(127, 0, 0, 20);

    #[test]
    fn an_offer_is_at_the_udp_endpoint_it_references() {
        use crate::protocol::sd::TransportProtocol::{Tcp, Udp};
        let options = [
            endpoint_option(Tcp, DEVICE_A, 30_501),
            endpoint_option(Udp, DEVICE_A, 30_502),
        ];
        assert_eq!(
            udp_or_tcp_ipv4_endpoint(options.iter()),
            Some(endpoint_key(Udp, DEVICE_A, 30_502).endpoint)
        );
    }

    #[test]
    fn an_offer_with_no_udp_endpoint_is_at_its_tcp_endpoint() {
        use crate::protocol::sd::TransportProtocol::Tcp;
        let options = [
            endpoint_option(Tcp, DEVICE_A, 30_501),
            endpoint_option(Tcp, DEVICE_A, 30_503),
        ];
        assert_eq!(
            udp_or_tcp_ipv4_endpoint(options.iter()),
            Some(endpoint_key(Tcp, DEVICE_A, 30_501).endpoint)
        );
    }

    #[test]
    fn stop_offer_without_endpoint_removes_the_senders_instance() {
        use crate::protocol::sd::TransportProtocol::Udp;
        let registry = registry_after(std::vec![
            (
                DEVICE_A,
                offer_message(1, 3, std::vec![endpoint_option(Udp, DEVICE_A, 30_509)])
            ),
            (
                DEVICE_B,
                offer_message(1, 3, std::vec![endpoint_option(Udp, DEVICE_B, 30_509)])
            ),
            (DEVICE_A, offer_message(1, 0, std::vec![])),
        ]);
        assert!(registry.get(endpoint_key(Udp, DEVICE_A, 30_509)).is_none());
        assert!(registry.get(endpoint_key(Udp, DEVICE_B, 30_509)).is_some());
    }

    #[test]
    fn an_offer_runs_out_after_its_ttl_unless_it_is_max_ttl() {
        use crate::protocol::sd::{MAX_TTL, TransportProtocol::Udp};
        let registry = registry_after(std::vec![
            (
                DEVICE_A,
                offer_message(1, 3, std::vec![endpoint_option(Udp, DEVICE_A, 30_509)])
            ),
            (
                DEVICE_B,
                offer_message(
                    1,
                    MAX_TTL,
                    std::vec![endpoint_option(Udp, DEVICE_B, 30_509)]
                )
            ),
        ]);
        let ticks_left = |ip| {
            registry
                .get(endpoint_key(Udp, ip, 30_509))
                .unwrap()
                .ticks_left
        };
        assert_eq!(ticks_left(DEVICE_A), Some(4));
        assert_eq!(ticks_left(DEVICE_B), None);
    }

    #[test]
    fn stop_offer_removes_an_instance_its_sender_offered_at_another_address() {
        use crate::protocol::sd::TransportProtocol::Udp;
        let registry = registry_after(std::vec![
            (
                DEVICE_A,
                offer_message(
                    1,
                    3,
                    std::vec![endpoint_option(Udp, DEVICE_A_SERVICES, 30_509)]
                )
            ),
            (DEVICE_A, offer_message(1, 0, std::vec![])),
        ]);
        assert!(
            registry
                .get(endpoint_key(Udp, DEVICE_A_SERVICES, 30_509))
                .is_none()
        );
    }

    #[test]
    fn stop_offer_removes_only_its_major_version() {
        use crate::protocol::sd::TransportProtocol::Udp;
        let registry = registry_after(std::vec![
            (
                DEVICE_A,
                offer_message(1, 3, std::vec![endpoint_option(Udp, DEVICE_A, 30_509)])
            ),
            (
                DEVICE_A,
                offer_message(2, 3, std::vec![endpoint_option(Udp, DEVICE_A, 30_510)])
            ),
            (DEVICE_A, offer_message(1, 0, std::vec![])),
        ]);
        assert!(registry.get(endpoint_key(Udp, DEVICE_A, 30_509)).is_none());
        assert!(registry.get(endpoint_key(Udp, DEVICE_A, 30_510)).is_some());
    }

    #[test]
    fn stop_offer_removes_every_endpoint_the_instance_was_offered_at() {
        use crate::protocol::sd::TransportProtocol::{Tcp, Udp};
        let both = std::vec![
            endpoint_option(Tcp, DEVICE_A, 30_501),
            endpoint_option(Udp, DEVICE_A, 30_502),
        ];
        let registry = registry_after(std::vec![
            (
                DEVICE_A,
                offer_message(1, 3, std::vec![endpoint_option(Tcp, DEVICE_A, 30_501)])
            ),
            (DEVICE_A, offer_message(1, 3, both.clone())),
            (DEVICE_A, offer_message(1, 0, both)),
        ]);
        assert!(registry.get(endpoint_key(Tcp, DEVICE_A, 30_501)).is_none());
        assert!(registry.get(endpoint_key(Udp, DEVICE_A, 30_502)).is_none());
    }

    /// Regression for ad515c3 (source-keyed registry): drives
    /// `handle_discovery_datagram` — the production auto-registration
    /// path — directly with real SD `OfferService` / `StopOfferService`
    /// payloads (via `RawPayload`/`VecSdHeader`, which unlike the
    /// `TestPayload` used elsewhere in this module actually implements
    /// `for_each_service_offer`), rather than poking the registry
    /// map directly. Two devices offer the identical
    /// `(service_id, instance_id)` — the fixed ECU-Extract-instance-id
    /// scenario — and a `StopOfferService` from one device must evict
    /// only that device's entry.
    #[test]
    #[allow(clippy::too_many_lines)]
    fn handle_discovery_datagram_keys_offers_by_device_ip() {
        use crate::Encode;
        use crate::RawPayload;
        use crate::protocol::sd::{self, Entry, Options, OptionsCount, ServiceEntry};
        use core::net::{Ipv4Addr, SocketAddr, SocketAddrV4};

        type RawInner = Inner<
            RawPayload,
            TokioTimer,
            NoE2E,
            TokioChannels,
            crate::client::bind_dispatch::SpawnerDispatch<
                TokioTransport,
                TokioSpawner,
                TokioBufferProvider,
            >,
        >;

        const SERVICE_ID: u16 = 0x1234;
        const INSTANCE_ID: u16 = 1;
        const DEVICE_A: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 10);
        const DEVICE_B: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 11);
        const PORT_A: u16 = 30_509;
        const PORT_B: u16 = 30_510;

        fn offer_header(service_addr: SocketAddrV4, is_offer: bool) -> crate::VecSdHeader {
            let service_entry = ServiceEntry {
                index_first_options_run: 0,
                index_second_options_run: 0,
                options_count: OptionsCount::new(1, 0),
                service_id: SERVICE_ID,
                instance_id: INSTANCE_ID,
                major_version: 1,
                ttl: 3,
                minor_version: 0,
            };
            let entry = if is_offer {
                Entry::OfferService(service_entry)
            } else {
                Entry::StopOfferService(service_entry)
            };
            let endpoint = Options::IpV4Endpoint {
                ip: *service_addr.ip(),
                protocol: sd::TransportProtocol::Udp,
                port: service_addr.port(),
            };
            crate::VecSdHeader {
                flags: sd::Flags::new_sd(sd::RebootFlag::RecentlyRebooted),
                entries: std::vec![entry],
                options: std::vec![endpoint],
            }
        }

        let mut session_tracker = SessionTracker::default();
        let mut service_registry = ServiceRegistry::default();
        let e2e: NoE2E = NoE2E;
        let (update_sender, _update_receiver) =
            TokioChannels::unbounded::<ClientUpdate<RawPayload>>();

        let addr_a = SocketAddrV4::new(DEVICE_A, PORT_A);
        let addr_b = SocketAddrV4::new(DEVICE_B, PORT_B);

        // Two OFFERs for the identical (service_id, instance_id) from two
        // distinct device IPs — each arrives as its own SD datagram, exactly
        // as real per-sender SD traffic does.
        for (request_id, source_ip, service_addr) in
            [(1u32, DEVICE_A, addr_a), (2u32, DEVICE_B, addr_b)]
        {
            let sd_header = offer_header(service_addr, true);
            let someip_header = protocol::Header::new_sd(
                request_id,
                sd_header.encoded_size().expect("encoded_size"),
            );
            RawInner::handle_discovery_datagram(
                SocketAddr::new(source_ip.into(), sd::MULTICAST_PORT),
                TransportKind::Multicast,
                someip_header,
                sd_header,
                &mut session_tracker,
                &mut service_registry,
                &e2e,
                &update_sender,
            );
        }

        let key_a = ServiceEndpointKey::udp(SERVICE_ID, SocketAddr::V4(addr_a));
        let key_b = ServiceEndpointKey::udp(SERVICE_ID, SocketAddr::V4(addr_b));
        assert_eq!(
            service_registry.get(key_a).map(|info| info.instance_id),
            Some(INSTANCE_ID),
            "device A's offer must resolve to device A's entry"
        );
        assert_eq!(
            service_registry.get(key_b).map(|info| info.instance_id),
            Some(INSTANCE_ID),
            "device A's second offer must not have shadowed device B's entry"
        );

        // StopOffer from device A only — device B's entry must survive.
        // This is the exact "StopOffer evicts all" regression: before
        // ad515c3, the registry was keyed by (service_id, instance_id)
        // alone, so removing A's entry would have removed B's too.
        let stop_header = offer_header(addr_a, false);
        let someip_header =
            protocol::Header::new_sd(3, stop_header.encoded_size().expect("encoded_size"));
        RawInner::handle_discovery_datagram(
            SocketAddr::new(DEVICE_A.into(), sd::MULTICAST_PORT),
            TransportKind::Multicast,
            someip_header,
            stop_header,
            &mut session_tracker,
            &mut service_registry,
            &e2e,
            &update_sender,
        );

        assert!(
            service_registry.get(key_a).is_none(),
            "device A's entry must be evicted by its StopOffer"
        );
        assert_eq!(
            service_registry.get(key_b).map(|info| info.instance_id),
            Some(INSTANCE_ID),
            "device B's entry must survive device A's StopOffer"
        );
    }
}
