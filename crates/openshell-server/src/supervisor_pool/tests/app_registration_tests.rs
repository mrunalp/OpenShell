// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::auth::principal::{Principal, SupervisorPrincipal};
use crate::grpc::service_advertisement::{accept, test_support::installed_fixture};
use crate::grpc::service_discovery::get_snapshot;
use crate::grpc::supervisor_host::SupervisorHostService;
use crate::grpc::test_support::authed_request;
use openshell_core::proto::GetServiceRouteSnapshotRequest;
use openshell_core::proto::compute::v1::{
    ResolveSupervisorAppEndpointRequest, ResolveSupervisorAppEndpointResponse,
    SupervisorAppEndpoint, compute_driver_app_endpoints_server::ComputeDriverAppEndpoints,
};
use openshell_supervisor_control::proto::{
    HostGatewayMessage, HostHeartbeat, HostHello, HostMessage, PoolMember, host_gateway_message,
    host_message, supervisor_host_client::SupervisorHostClient,
    supervisor_host_server::SupervisorHostServer,
};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use tokio_stream::wrappers::{ReceiverStream, TcpListenerStream};
use tonic::{Request, Response, Status};

#[derive(Default)]
struct RecoveringResolver {
    available: AtomicBool,
    calls: AtomicUsize,
}

#[tonic::async_trait]
impl ComputeDriverAppEndpoints for RecoveringResolver {
    async fn resolve_supervisor_app_endpoint(
        &self,
        request: Request<ResolveSupervisorAppEndpointRequest>,
    ) -> Result<Response<ResolveSupervisorAppEndpointResponse>, Status> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if !self.available.load(Ordering::SeqCst) {
            return Err(Status::unavailable("injected listener resolver outage"));
        }
        let request = request.into_inner();
        Ok(Response::new(ResolveSupervisorAppEndpointResponse {
            member_id: request.member_id,
            runtime_address: request.runtime_address,
            endpoint: Some(SupervisorAppEndpoint {
                host: "10.0.0.7".into(),
                port: 9443,
            }),
        }))
    }
}

async fn snapshot(state: &Arc<crate::ServerState>) -> openshell_core::proto::ServiceRouteSnapshot {
    get_snapshot(
        state,
        authed_request(GetServiceRouteSnapshotRequest {
            workspace_scope: Some(openshell_core::proto::workspace_selector("default")),
        }),
    )
    .await
    .unwrap()
    .into_inner()
    .snapshot
    .unwrap()
}

async fn connect_host(
    client: &mut SupervisorHostClient<tonic::transport::Channel>,
    epoch: u64,
    address: &str,
) -> (
    tokio::sync::mpsc::Sender<HostMessage>,
    Result<tonic::Streaming<HostGatewayMessage>, Status>,
) {
    let (tx, rx) = tokio::sync::mpsc::channel(8);
    tx.send(HostMessage {
        payload: Some(host_message::Payload::Hello(HostHello {
            instance_id: "host-process".into(),
            connection_epoch: epoch,
            member: Some(PoolMember {
                member_id: "host".into(),
                runtime_address: address.into(),
            }),
            ..Default::default()
        })),
    })
    .await
    .unwrap();
    (
        tx,
        client
            .attach(ReceiverStream::new(rx))
            .await
            .map(Response::into_inner),
    )
}

#[tokio::test]
async fn gateway_retries_listener_registration_and_publishes_without_host_reconnect() {
    let (mut state, owner, report) = installed_fixture().await;
    let resolver = Arc::new(RecoveringResolver::default());
    let controller = SupervisorHostController::new();
    let inner = Arc::get_mut(&mut state).unwrap();
    inner.compute = inner
        .compute
        .clone()
        .with_app_endpoint_resolver(Some(resolver.clone()))
        .with_supervisor_host(Some(controller.clone()));
    state
        .store
        .delete(MEMBER_OBJECT_TYPE, &member_object_id("host"))
        .await
        .unwrap();
    // Keep the fixture's durable assignment/attachment evidence, but let the
    // real membership task publish this new host's listener registration.
    let pool = SupervisorPool::new(
        state.store.clone(),
        controller.clone(),
        Fixture::new().await.authority,
        state.credentials.clone(),
        state.replica_id.clone(),
        Arc::default(),
        Some(9443),
    );
    let (shutdown, shutdown_rx) = tokio::sync::watch::channel(false);
    pool.start_membership_heartbeat(shutdown_rx);
    let route = "pool-route:sandbox";
    controller.update_pool(
        PoolView {
            owners: BTreeMap::from([(
                route.into(),
                InstanceOwner {
                    member_id: "host".into(),
                    process_id: "host-process".into(),
                    auth_epoch: owner.auth_epoch.unwrap().get(),
                    supervisor_instance_id: None,
                    takeover: None,
                    pinned_node: None,
                },
            )]),
            desired: BTreeSet::from([route.into()]),
            assignments: BTreeMap::from([(
                route.into(),
                SandboxInstanceAssignment {
                    route: route.into(),
                    sandbox_id: "sandbox".into(),
                    ..Default::default()
                },
            )]),
            ..Default::default()
        },
        tokio::time::Instant::now(),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    // Authentication is injected at the transport boundary; the production
    // gateway handler, controller, resolver and membership writer run unchanged.
    let service = SupervisorHostServer::with_interceptor(
        SupervisorHostService::new(state.clone()),
        |mut request: Request<()>| {
            request
                .extensions_mut()
                .insert(Principal::Supervisor(SupervisorPrincipal {
                    identity: openshell_supervisor_control::HostIdentity {
                        subject: "test-host".into(),
                        token_id: "test-token".into(),
                        expires_at: i64::MAX,
                        node: None,
                    },
                }));
            Ok(request)
        },
    );
    let server = tokio::spawn(
        tonic::transport::Server::builder()
            .add_service(service)
            .serve_with_incoming(TcpListenerStream::new(listener)),
    );
    let mut client = SupervisorHostClient::connect(format!("http://{address}"))
        .await
        .unwrap();
    let (tx, stream) = connect_host(&mut client, 1, "10.0.9.9:5500").await;
    let mut stream = stream.unwrap();
    let Some(host_gateway_message::Payload::Accepted(accepted)) =
        stream.message().await.unwrap().unwrap().payload
    else {
        panic!("host must attach during the resolver outage");
    };
    let heartbeat_tx = tx.clone();
    let heartbeat = tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(1));
        loop {
            interval.tick().await;
            if heartbeat_tx
                .send(HostMessage {
                    payload: Some(host_message::Payload::Heartbeat(HostHeartbeat::default())),
                })
                .await
                .is_err()
            {
                return;
            }
        }
    });
    let revision = tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            if let Some(host_gateway_message::Payload::Assignments(assignments)) =
                stream.message().await.unwrap().unwrap().payload
            {
                assert_eq!(assignments.instances.len(), 1);
                assert_eq!(assignments.instances[0].route, route);
                break assignments.revision;
            }
        }
    })
    .await
    .expect("resolver outage must not prevent assignment delivery");
    tokio::time::timeout(Duration::from_secs(5), async {
        while resolver.calls.load(Ordering::SeqCst) == 0 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
    assert_eq!(
        accept(&state, &owner, &report).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    assert!(snapshot(&state).await.routes.is_empty());
    assert!(controller.connected_members()[0].app_endpoint.is_none());
    resolver.available.store(true, Ordering::SeqCst);
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let record = state
                .store
                .get(MEMBER_OBJECT_TYPE, &member_object_id("host"))
                .await
                .unwrap();
            if let Some(record) = record {
                let member: MemberPayload = serde_json::from_slice(&record.payload).unwrap();
                if member.app_endpoint.is_some() {
                    break;
                }
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("background retry must persist the listener on the same session");
    accept(&state, &owner, &report).await.unwrap();
    let published = snapshot(&state).await;
    assert_eq!(published.routes.len(), 1);
    let endpoint = published.routes[0].endpoint.as_ref().unwrap();
    assert_eq!(endpoint.host, "10.0.0.7");
    assert_eq!(endpoint.port, 9443);
    assert!(resolver.calls.load(Ordering::SeqCst) >= 2);
    let before = controller.connected_members();
    let (_, conflict) = connect_host(&mut client, 2, "10.0.9.10:5500").await;
    assert_eq!(
        conflict.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    assert_eq!(controller.connected_members(), before);
    pool.refresh_members().await;
    let stored = state
        .store
        .get(MEMBER_OBJECT_TYPE, &member_object_id("host"))
        .await
        .unwrap()
        .unwrap();
    let stored: MemberPayload = serde_json::from_slice(&stored.payload).unwrap();
    assert_eq!(stored.runtime_address, "10.0.9.9:5500");
    assert_eq!(stored.app_endpoint.unwrap().host, "10.0.0.7");
    assert_eq!(snapshot(&state).await.routes.len(), 1);
    let members = controller.connected_members();
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].process_id, "host-process");
    // The same inbound stream remains usable; no second hello/attach is sent.
    assert!(!accepted.session_id.is_empty());
    tx.send(HostMessage {
        payload: Some(host_message::Payload::Status(
            openshell_supervisor_control::proto::HostStatus {
                applied_revision: revision,
                instances: vec![SandboxInstanceStatus {
                    route: route.into(),
                    sandbox_id: "sandbox".into(),
                    phase: SandboxInstancePhase::Supervising as i32,
                    ready: true,
                    ..Default::default()
                }],
                ..Default::default()
            },
        )),
    })
    .await
    .unwrap();
    tokio::time::timeout(Duration::from_secs(5), async {
        while controller.member_reports().is_empty() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the original host stream must still process status reports");
    // A consistent reconnect still succeeds from the cached binding while
    // the external listener resolver is unavailable.
    resolver.available.store(false, Ordering::SeqCst);
    let calls = resolver.calls.load(Ordering::SeqCst);
    let (_reconnect_tx, reconnect) = connect_host(&mut client, 2, "10.0.9.9:5500").await;
    let mut reconnect = reconnect.unwrap();
    let Some(host_gateway_message::Payload::Accepted(reconnected)) =
        reconnect.message().await.unwrap().unwrap().payload
    else {
        panic!("consistent reconnect must succeed during a listener outage");
    };
    assert_ne!(accepted.session_id, reconnected.session_id);
    pool.refresh_members().await;
    assert_eq!(snapshot(&state).await.routes.len(), 1);
    assert_eq!(resolver.calls.load(Ordering::SeqCst), calls);
    shutdown.send(true).unwrap();
    heartbeat.abort();
    server.abort();
}
