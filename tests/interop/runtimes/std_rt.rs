//! `SomeipUnderTest` over simple-someip's tokio `Client` and `Server`.
//!
//! The Client's `subscribe` completes once the Subscribe is sent, and the
//! Client does not report the server's Ack or Nack, so this adapter never
//! produces `Subscribed`.

use std::net::{IpAddr, Ipv4Addr, SocketAddr, SocketAddrV4};
use std::sync::{Arc, Mutex, mpsc};
use std::time::Duration;

use simple_someip::NoE2E;
use simple_someip::ServiceInstance;
use simple_someip::protocol::sd::{Options, TransportProtocol};
use simple_someip::protocol::{
    Header, Message, MessageId, MessageType, MessageTypeField, ReturnCode,
};
use simple_someip::server::Offering;
use simple_someip::server::{EventPublisher, ServerConfig, SubscriptionManager};
use simple_someip::{
    Client, ClientUpdate, ClientUpdates, PayloadWireFormat, RawPayload, Server, ServerDeps,
    ServiceEndpointKey, ServiceOffer, TokioChannels, TokioSocket,
};
use tokio::runtime::Runtime;
use tokio::task::JoinHandle;

use crate::interop::consts::*;
use crate::interop::runtime::*;

type E2eHandle = NoE2E;
type StdClient = Client<RawPayload, Arc<std::sync::RwLock<Ipv4Addr>>, TokioChannels>;
type Publisher = Arc<
    EventPublisher<
        E2eHandle,
        Arc<tokio::sync::RwLock<SubscriptionManager>>,
        Arc<TokioSocket>,
        TokioSocket,
    >,
>;

/// TTL of the SubscribeEventgroup entries the client sends.
const SUBSCRIBE_TTL_S: u32 = 3;

/// Where the server's request callback (a plain `fn`) reports requests.
static REQUESTS: Mutex<Option<mpsc::Sender<Observation>>> = Mutex::new(None);

pub struct StdRt {
    rt: Runtime,
    obs: mpsc::Receiver<Observation>,
    client: Option<StdClient>,
    /// The discovered `SVC`/`INST` endpoint, set by the update task.
    service: Arc<Mutex<Option<ServiceEndpointKey>>>,
    /// The offered service and its publisher.
    publisher: Option<(u16, Publisher)>,
    event_session: u16,
    tasks: Vec<JoinHandle<()>>,
}

impl SomeipUnderTest for StdRt {
    const NAME: &'static str = "std runtime";

    fn start(setup: Setup) -> Self {
        let rt = tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("could not build the tokio runtime");
        let (tx, obs) = mpsc::channel();
        let service = Arc::new(Mutex::new(None));
        let mut tasks = Vec::new();
        let client = setup.consume.map(|consume| {
            rt.block_on(start_client(
                consume,
                tx.clone(),
                service.clone(),
                &mut tasks,
            ))
        });
        let publisher = setup.offer.map(|offer| {
            let publisher = rt.block_on(start_server(&offer, tx.clone(), &mut tasks));
            (offer.service, publisher)
        });
        Self {
            rt,
            obs,
            client,
            service,
            publisher,
            event_session: 0,
            tasks,
        }
    }

    fn stop_offer(&mut self) {
        unsupported(
            Self::NAME,
            "stopping an offer (the Server has no stop-offer API)",
        )
    }

    fn publish(&mut self, event: u16, payload: &[u8]) {
        self.event_session = self.event_session.wrapping_add(1).max(1);
        let request_id = u32::from(self.event_session);
        let (service, publisher) = self
            .publisher
            .as_ref()
            .unwrap_or_else(|| panic!("{}: publish without an offer", Self::NAME));
        self.rt
            .block_on(
                publisher
                    .publish_raw_event(*service, INST, EG, event, request_id, 1, MAJOR, payload),
            )
            .unwrap_or_else(|e| panic!("{}: publishing 0x{event:04X} failed: {e:?}", Self::NAME));
    }

    /// The Server has no field support (no initial value on subscribe), so a
    /// field update is published like an event.
    fn set_field(&mut self, field: u16, payload: &[u8]) {
        self.publish(field, payload);
    }

    fn unsubscribe(&mut self) {
        unsupported(
            Self::NAME,
            "unsubscribing (the Client has no unsubscribe API)",
        )
    }

    fn call(&mut self, method: u16, payload: &[u8], timeout: Duration) -> CallOutcome {
        let (client, key) = self.client_and_service();
        let msg = request(method, payload, MessageType::Request);
        // `timeout` registers its timer when it is created, so it must be
        // created inside the runtime.
        match self
            .rt
            .block_on(async { tokio::time::timeout(timeout, client.request(key, msg)).await })
        {
            Err(_elapsed) => CallOutcome::NoReply,
            Ok(Ok(p)) => CallOutcome::Response {
                return_code: None,
                payload: p.raw_bytes().unwrap_or_default().to_vec(),
            },
            Ok(Err(simple_someip::client::Error::ErrorReply {
                message_type: MessageType::Response,
                return_code,
                ..
            })) => CallOutcome::Response {
                return_code: Some(return_code.as_u8()),
                payload: Vec::new(),
            },
            Ok(Err(simple_someip::client::Error::ErrorReply { return_code, .. })) => {
                CallOutcome::Error {
                    return_code: return_code.as_u8(),
                }
            }
            Ok(Err(e)) => panic!("{}: request 0x{method:04X} failed: {e:?}", Self::NAME),
        }
    }

    fn fire_and_forget(&mut self, method: u16, payload: &[u8]) {
        let (client, key) = self.client_and_service();
        let msg = request(method, payload, MessageType::RequestNoReturn);
        let pending = self
            .rt
            .block_on(client.send_to_service(key, msg))
            .unwrap_or_else(|e| panic!("{}: sending 0x{method:04X} failed: {e:?}", Self::NAME));
        drop(pending);
    }

    fn next(&mut self, timeout: Duration) -> Option<Observation> {
        self.obs.recv_timeout(timeout).ok()
    }
}

impl StdRt {
    fn client_and_service(&self) -> (&StdClient, ServiceEndpointKey) {
        let client = self
            .client
            .as_ref()
            .unwrap_or_else(|| panic!("{}: method call without a consumer", Self::NAME));
        let key =
            self.service.lock().unwrap().unwrap_or_else(|| {
                panic!("{}: method call before 0x{SVC:04X} was found", Self::NAME)
            });
        (client, key)
    }
}

impl Drop for StdRt {
    fn drop(&mut self) {
        if let Some(client) = self.client.take() {
            client.shut_down();
        }
        for task in &self.tasks {
            task.abort();
        }
        if self.publisher.is_some() {
            *REQUESTS.lock().unwrap_or_else(|e| e.into_inner()) = None;
        }
    }
}

async fn start_client(
    consume: Consume,
    tx: mpsc::Sender<Observation>,
    service: Arc<Mutex<Option<ServiceEndpointKey>>>,
    tasks: &mut Vec<JoinHandle<()>>,
) -> StdClient {
    let (client, updates, run) = StdClient::new_with_loopback(OUR_IP, true);
    tasks.push(tokio::spawn(run));
    client
        .bind_discovery()
        .await
        .expect("std runtime: bind_discovery failed");
    tasks.push(tokio::spawn(report_updates(
        client.clone(),
        updates,
        consume.subscribe,
        tx,
        service,
    )));
    client
}

/// Turns client updates into observations. The first time `SVC`/`INST` is
/// offered, it registers the endpoint (so method calls can reach it) and, if
/// asked, subscribes to `EG` — before reporting the offer, so a scenario that
/// sees `ServiceAvailable` can call straight away.
///
/// Entries are reported as the library interprets them: every `OfferService`
/// is a `ServiceAvailable` at the endpoint the library's own offered-endpoint
/// mapping assigns it (the one its client registers). A `StopOfferService`
/// (an Offer entry with TTL 0) and an `OfferExpired` update are each a
/// `ServiceGone`.
async fn report_updates(
    client: StdClient,
    mut updates: ClientUpdates<RawPayload, TokioChannels>,
    subscribe: bool,
    tx: mpsc::Sender<Observation>,
    service: Arc<Mutex<Option<ServiceEndpointKey>>>,
) {
    let mut found = false;
    while let Some(update) = updates.recv().await {
        let mut out = Vec::new();
        match update {
            ClientUpdate::DiscoveryUpdated(msg) => {
                // With multicast loopback on, the client also hears our own SD.
                if msg.source.ip() == IpAddr::V4(OUR_IP) {
                    continue;
                }
                let sd = RawPayload::new_sd_payload(&msg.sd_header);
                for offer in sd.service_offers() {
                    let (instance, options) = match offer {
                        ServiceOffer::Offer { instance, options } => (instance, options),
                        ServiceOffer::Stop { instance } => {
                            out.push(Observation::ServiceGone {
                                service: instance.service.service_id(),
                                instance: instance.service.instance_id(),
                            });
                            continue;
                        }
                        other => {
                            eprintln!("std runtime: {other:?} not reported");
                            continue;
                        }
                    };
                    let udp = options.clone().find_map(|option| match *option {
                        Options::IpV4Endpoint {
                            ip,
                            protocol: TransportProtocol::Udp,
                            port,
                        } => Some(SocketAddrV4::new(ip, port)),
                        _ => None,
                    });
                    let Some(endpoint) = udp else {
                        eprintln!(
                            "std runtime: offer for 0x{:04X} without a UDP IPv4 endpoint: {:?}",
                            instance.service.service_id(),
                            options.collect::<Vec<_>>()
                        );
                        continue;
                    };
                    if !found
                        && instance.service.service_id() == SVC
                        && instance.service.instance_id() == INST
                    {
                        found = true;
                        let key = ServiceEndpointKey::udp(SVC, SocketAddr::V4(endpoint));
                        *service.lock().unwrap() = Some(key);
                        out.extend(use_service(&client, key, subscribe).await);
                    }
                    out.push(Observation::ServiceAvailable {
                        service: instance.service.service_id(),
                        instance: instance.service.instance_id(),
                        endpoint,
                    });
                }
            }
            ClientUpdate::Unicast { message, .. } => {
                let header = message.header();
                let id = header.message_id();
                let kind = header.message_type().message_type();
                if kind == MessageType::Notification {
                    out.push(Observation::Event {
                        service: id.service_id(),
                        event: id.method_id(),
                        payload: message.payload().raw_bytes().unwrap_or_default().to_vec(),
                    });
                } else {
                    eprintln!(
                        "std runtime: unicast 0x{:04X}/0x{:04X} {kind:?} return code {:?} \
                         is not a notification; not reported",
                        id.service_id(),
                        id.method_id(),
                        header.return_code(),
                    );
                }
            }
            ClientUpdate::ErrorReply { header, source, .. } => {
                eprintln!(
                    "std runtime: error reply from {source} with return code {:?} \
                     answers no request; not reported",
                    header.return_code(),
                );
            }
            ClientUpdate::Error(e) => out.push(Observation::RuntimeError {
                message: e.to_string(),
            }),
            ClientUpdate::OfferExpired {
                endpoint,
                instance_id,
                ..
            } => out.push(Observation::ServiceGone {
                service: endpoint.service_id,
                instance: instance_id,
            }),
            ClientUpdate::SenderRebooted(addr) => {
                eprintln!("std runtime: client reported that {addr} rebooted");
            }
            other => eprintln!("std runtime: {other:?} not reported"),
        }
        for o in out {
            if tx.send(o).is_err() {
                return;
            }
        }
    }
}

/// Registers `key` and subscribes if asked, reporting any library error.
async fn use_service(
    client: &StdClient,
    key: ServiceEndpointKey,
    subscribe: bool,
) -> Option<Observation> {
    let error = |what: &str, e: simple_someip::client::Error| Observation::RuntimeError {
        message: format!("{what}: {e}"),
    };
    if let Err(e) = client.add_endpoint(key, INST, CLIENT_PORT).await {
        return Some(error("add_endpoint", e));
    }
    if subscribe
        && let Err(e) = client
            .subscribe(key, MAJOR, SUBSCRIBE_TTL_S, EG, CLIENT_PORT)
            .await
    {
        return Some(error("subscribe", e));
    }
    None
}

async fn start_server(
    offer: &Offer,
    tx: mpsc::Sender<Observation>,
    tasks: &mut Vec<JoinHandle<()>>,
) -> Publisher {
    *REQUESTS.lock().unwrap_or_else(|e| e.into_inner()) = Some(tx);
    let config = ServerConfig::new(
        Offering::new(ServiceInstance::new(offer.service, INST, MAJOR).unwrap())
            .with_local_port(SERVER_PORT)
            .with_ttl(Duration::from_secs(u64::from(offer.ttl_s)))
            .with_event_group(EG),
    )
    .with_interface(OUR_IP);
    let deps = ServerDeps::tokio().with_non_sd_observer(Some((on_request, 0)));
    let (server, handles, _run): (Server<_, _, _, _>, _, _) =
        Server::new_with_deps(deps, config, true)
            .await
            .expect("std runtime: Server::new_with_deps failed");
    let run = server.run();
    tasks.push(tokio::spawn(async move {
        if let Err(e) = run.await {
            eprintln!("std runtime: server stopped: {e:?}");
        }
    }));
    handles.publisher
}

/// The server's non-SD request callback: reports the request and echoes its
/// payload as the response.
fn on_request(
    _ctx: usize,
    _source: SocketAddrV4,
    service: u16,
    method: u16,
    payload: &[u8],
    _e2e_status: Option<simple_someip::E2EStatus>,
    response_out: &mut [u8],
) -> i32 {
    if let Ok(guard) = REQUESTS.lock()
        && let Some(tx) = guard.as_ref()
    {
        let _ = tx.send(Observation::Request {
            service,
            method,
            no_return: None,
            session: None,
            payload: payload.to_vec(),
        });
    }
    let n = payload.len().min(response_out.len());
    response_out[..n].copy_from_slice(&payload[..n]);
    i32::try_from(n).unwrap_or(-1)
}

fn request(method: u16, payload: &[u8], kind: MessageType) -> Message<RawPayload> {
    let id = MessageId::new_from_service_and_method(SVC, method);
    Message::new(
        Header::new(
            id,
            0,
            1,
            MAJOR,
            MessageTypeField::new(kind, false),
            ReturnCode::Ok,
            payload.len(),
        ),
        RawPayload::from_payload_bytes(id, payload).expect("a raw payload always parses"),
    )
}
