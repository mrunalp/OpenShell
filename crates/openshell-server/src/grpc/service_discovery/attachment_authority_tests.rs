// SPDX-License-Identifier: Apache-2.0

use super::*;
use crate::grpc::service_advertisement::{
    accept,
    test_support::{installed_fixture, shared_assignment},
};
use crate::supervisor_owner::{OWNER_TTL, OwnerGuard, SupervisorOwnerIndex};
use openshell_core::proto::SupervisorServiceAdvertisement;
use openshell_core::proto::compute::v1::{
    ResolveSupervisorAppEndpointRequest, ResolveSupervisorAppEndpointResponse,
    SupervisorAppEndpoint, compute_driver_app_endpoints_server::ComputeDriverAppEndpoints,
};
use openshell_supervisor_control::proto::{HostHello, PoolMember};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

#[derive(Default)]
struct EndpointProbe {
    unavailable: AtomicBool,
    absent: AtomicBool,
    calls: AtomicUsize,
}

#[tonic::async_trait]
impl ComputeDriverAppEndpoints for EndpointProbe {
    async fn resolve_supervisor_app_endpoint(
        &self,
        request: Request<ResolveSupervisorAppEndpointRequest>,
    ) -> Result<Response<ResolveSupervisorAppEndpointResponse>, Status> {
        self.calls.fetch_add(1, Ordering::SeqCst);
        if self.unavailable.load(Ordering::SeqCst) {
            return Err(Status::unavailable("injected registration outage"));
        }
        let request = request.into_inner();
        Ok(Response::new(ResolveSupervisorAppEndpointResponse {
            member_id: request.member_id,
            runtime_address: request.runtime_address,
            endpoint: (!self.absent.load(Ordering::SeqCst)).then(|| SupervisorAppEndpoint {
                host: "10.0.0.7".into(),
                port: 9443,
            }),
        }))
    }
}

async fn fixture() -> (
    Arc<ServerState>,
    OwnerGuard,
    SupervisorServiceAdvertisement,
    Arc<EndpointProbe>,
) {
    let (mut state, owner, report) = installed_fixture().await;
    let probe = Arc::new(EndpointProbe::default());
    let inner = Arc::get_mut(&mut state).unwrap();
    inner.compute = inner
        .compute
        .clone()
        .with_app_endpoint_resolver(Some(probe.clone()));
    state
        .store
        .delete("supervisor_pool_member", "supervisor-pool-member:host")
        .await
        .unwrap();
    (state, owner, report, probe)
}

fn hello() -> HostHello {
    HostHello {
        instance_id: "host-process".into(),
        connection_epoch: 1,
        member: Some(PoolMember {
            member_id: "host".into(),
            runtime_address: "10.0.9.9:5500".into(),
        }),
        ..Default::default()
    }
}

async fn register_host(state: &ServerState) {
    let sandbox = state
        .store
        .get_message::<Sandbox>("sandbox")
        .await
        .unwrap()
        .unwrap();
    shared_assignment(state, &sandbox).await;
}

#[tokio::test]
async fn first_publication_requires_successful_host_registration() {
    let (state, owner, report, probe) = fixture().await;
    probe.unavailable.store(true, Ordering::SeqCst);
    assert_eq!(
        crate::supervisor_pool::app_registration::register(&state, &hello())
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unavailable
    );
    assert_eq!(
        accept(&state, &owner, &report).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    assert!(snapshot(&state, "default").await.unwrap().routes.is_empty());
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    probe.unavailable.store(false, Ordering::SeqCst);
    register_host(&state).await;
    accept(&state, &owner, &report).await.unwrap();
    assert_eq!(snapshot(&state, "default").await.unwrap().routes.len(), 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn missing_listener_remains_retryable_and_does_not_publish() {
    let (state, owner, report, probe) = fixture().await;
    probe.absent.store(true, Ordering::SeqCst);
    assert_eq!(
        crate::supervisor_pool::app_registration::register(&state, &hello())
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    assert!(snapshot(&state, "default").await.unwrap().routes.is_empty());
    probe.absent.store(false, Ordering::SeqCst);
    register_host(&state).await;
    accept(&state, &owner, &report).await.unwrap();
    assert_eq!(snapshot(&state, "default").await.unwrap().routes.len(), 1);
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn registered_host_publishes_and_changes_routes_during_a_driver_outage() {
    let (state, owner, mut report, probe) = fixture().await;
    register_host(&state).await;
    probe.unavailable.store(true, Ordering::SeqCst);
    accept(&state, &owner, &report).await.unwrap();
    let initial = index::Index::default()
        .refresh(&state, "default")
        .await
        .unwrap();
    assert_eq!(initial.routes.len(), 1);
    let mut service = state
        .store
        .get_message::<openshell_core::proto::ServiceEndpoint>("endpoint")
        .await
        .unwrap()
        .unwrap();
    service.target_port = 9090;
    state.store.put_message(&service).await.unwrap();
    let sandbox = state
        .store
        .get_message::<Sandbox>("sandbox")
        .await
        .unwrap()
        .unwrap();
    let config = crate::grpc::policy::build_sandbox_config_snapshot(&state, &sandbox)
        .await
        .unwrap();
    report.configuration_instance_id = config.configuration_instance_id;
    report.config_revision = config.config_revision;
    report.routes = config.service_routes;
    report.lease_sequence += 1;
    accept(&state, &owner, &report).await.unwrap();
    let rebuilt = index::Index::default()
        .refresh(&state, "default")
        .await
        .unwrap();
    assert_eq!(rebuilt.routes.len(), 1);
    assert_eq!(report.routes[0].target_port, 9090);
    assert_ne!(
        initial.routes[0].installation_version,
        rebuilt.routes[0].installation_version
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn same_host_process_reconnect_reuses_registration_but_replacement_revalidates() {
    let (state, owner, report, probe) = fixture().await;
    register_host(&state).await;
    accept(&state, &owner, &report).await.unwrap();
    probe.unavailable.store(true, Ordering::SeqCst);
    let mut greeting = hello();
    greeting.connection_epoch = 2;
    crate::supervisor_pool::app_registration::register(&state, &greeting)
        .await
        .unwrap();
    let owners = SupervisorOwnerIndex::new(state.store.clone(), OWNER_TTL);
    owners.release_if_current(&owner).await.unwrap();
    let reconnect = owners
        .publish_term(
            "sandbox",
            "reconnected",
            "instance",
            2,
            owner.auth_epoch,
            "replica",
            "local://replica",
        )
        .await
        .unwrap();
    accept(&state, &reconnect, &report).await.unwrap();
    assert_eq!(
        index::Index::default()
            .refresh(&state, "default")
            .await
            .unwrap()
            .routes
            .len(),
        1
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    greeting.member.as_mut().unwrap().runtime_address = "10.0.9.10:5500".into();
    assert_eq!(
        crate::supervisor_pool::app_registration::register(&state, &greeting)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::FailedPrecondition
    );
    greeting.member.as_mut().unwrap().runtime_address = "10.0.9.9:5500".into();
    greeting.instance_id = "replacement-process".into();
    assert_eq!(
        crate::supervisor_pool::app_registration::register(&state, &greeting)
            .await
            .unwrap_err()
            .code(),
        tonic::Code::Unavailable
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn shared_reports_require_a_registered_assignment() {
    let (state, owner, report, probe) = fixture().await;
    assert_eq!(
        accept(&state, &owner, &report).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    register_host(&state).await;
    let sandbox = state
        .store
        .get_message::<Sandbox>("sandbox")
        .await
        .unwrap()
        .unwrap();
    let identity = crate::auth::sandbox_session::PersistedSandboxIdentity::read(
        &sandbox.metadata.as_ref().unwrap().annotations,
    )
    .unwrap();
    let binding_id = crate::supervisor_pool::app_assignment::object_id(
        "sandbox",
        identity.runtime_generation.as_str(),
    );
    state
        .store
        .delete(
            crate::supervisor_pool::app_assignment::OBJECT_TYPE,
            &binding_id,
        )
        .await
        .unwrap();
    assert_eq!(
        accept(&state, &owner, &report).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 1);
    register_host(&state).await;
    accept(&state, &owner, &report).await.unwrap();
    let row = state
        .store
        .get(OBJECT_TYPE, "service-installation:sandbox")
        .await
        .unwrap()
        .unwrap();
    let mut installation: Installation = serde_json::from_slice(&row.payload).unwrap();
    installation.pool_route.clear();
    state
        .store
        .put(
            &row.object_type,
            &row.id,
            &row.name,
            &row.workspace,
            &serde_json::to_vec(&installation).unwrap(),
            None,
        )
        .await
        .unwrap();
    assert!(
        index::Index::default()
            .refresh(&state, "default")
            .await
            .unwrap()
            .routes
            .is_empty()
    );
}

#[tokio::test]
async fn a_disabled_app_listener_does_not_register_host_endpoints() {
    let (mut state, _, _, probe) = fixture().await;
    Arc::get_mut(&mut state)
        .unwrap()
        .config
        .supervisor_app_listener
        .enabled = false;
    assert!(
        crate::supervisor_pool::app_registration::register(&state, &hello())
            .await
            .unwrap()
            .is_none()
    );
    assert_eq!(probe.calls.load(Ordering::SeqCst), 0);
}

#[tokio::test]
async fn removing_an_assignment_withdraws_its_registered_route() {
    let (state, owner, report, _) = fixture().await;
    register_host(&state).await;
    accept(&state, &owner, &report).await.unwrap();
    assert_eq!(
        index::Index::default()
            .refresh(&state, "default")
            .await
            .unwrap()
            .routes
            .len(),
        1
    );
    state
        .store
        .delete("supervisor_instance_assignment", "assignment:sandbox")
        .await
        .unwrap();
    assert!(
        index::Index::default()
            .refresh(&state, "default")
            .await
            .unwrap()
            .routes
            .is_empty()
    );
    assert_eq!(
        accept(&state, &owner, &report).await.unwrap_err().code(),
        tonic::Code::FailedPrecondition
    );
}
