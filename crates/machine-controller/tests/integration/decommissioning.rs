/*
 * SPDX-FileCopyrightText: Copyright (c) 2026 NVIDIA CORPORATION & AFFILIATES. All rights reserved.
 * SPDX-License-Identifier: Apache-2.0
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 * http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use axum::body::{Body, to_bytes};
use axum::extract::Request;
use axum::http::Method;
use axum::middleware::{Next, from_fn};
use axum::response::Response;
use bmc_mock::test_support::{TEST_MAC_POOL, serve_https};
use bmc_mock::{DpuMachineInfo, DpuSettings, HardwareType, MachineInfo, MachineRouterOptions};
use carbide_redfish::libredfish::test_support::RedfishSim;
use carbide_redfish::libredfish::{RedfishAuth, RedfishClientCreationError, RedfishClientPool};
use carbide_secrets::credentials::CredentialReader;
use carbide_test_harness::prelude::*;
use carbide_uuid::machine::DpuMachineId;
use libredfish::model::service_root::RedfishVendor;
use libredfish::{Endpoint, Redfish};
use model::machine::{DecommissioningState, DeconfiguringDpuState, ManagedHostState};
use serde_json::{Value, json};
use tokio_util::sync::CancellationToken;

use crate::env::Env;

const BIOS_SETTINGS: &str = "/Bios/Settings";
const COMPUTER_SYSTEM_RESET: &str = "/Actions/ComputerSystem.Reset";

/// A state-changing request that reached the DPU BMC.
#[derive(Debug)]
struct Write {
    method: Method,
    path: String,
    body: Value,
}

type Writes = Arc<Mutex<Vec<Write>>>;

/// Records every request that changes the BMC; reads pass through untouched.
async fn record_writes(writes: Writes, request: Request, next: Next) -> Response {
    if request.method() == Method::GET {
        return next.run(request).await;
    }
    let (parts, body) = request.into_parts();
    let bytes = to_bytes(body, usize::MAX).await.unwrap();
    writes.lock().unwrap().push(Write {
        method: parts.method.clone(),
        path: parts.uri.path().to_owned(),
        body: serde_json::from_slice(&bytes).unwrap_or(Value::Null),
    });
    next.run(Request::from_parts(parts, Body::from(bytes)))
        .await
}

/// Sends the DPU's BMC traffic to the mock BMC server and everything else to the simulator.
struct DpuBmcPool {
    endpoint: Endpoint,
    http: libredfish::RedfishClientPool,
    sim: Arc<RedfishSim>,
}

#[async_trait]
impl RedfishClientPool for DpuBmcPool {
    async fn create_client(
        &self,
        host: &str,
        port: Option<u16>,
        auth: RedfishAuth,
        vendor: Option<RedfishVendor>,
    ) -> Result<Box<dyn Redfish>, RedfishClientCreationError> {
        if port != self.endpoint.port {
            return self.sim.create_client(host, port, auth, vendor).await;
        }
        self.http
            .create_client(self.endpoint.clone())
            .await
            .map_err(RedfishClientCreationError::RedfishError)
    }

    fn credential_reader(&self) -> &dyn CredentialReader {
        self.sim.credential_reader()
    }
}

struct Fixture {
    env: Env,
    host: TestManagedHost,
    writes: Writes,
    // Keeps the mock BMC serving for the life of the test.
    _server: bmc_mock::CombinedServer,
}

impl Fixture {
    /// `dpu_wait_time` is how long a restarted DPU is given to apply its factory reset.
    async fn new(pool: PgPool, dpu_wait_time: chrono::Duration) -> Self {
        let machine = MachineInfo::Dpu(DpuMachineInfo::new(
            HardwareType::DellPowerEdgeR750,
            &mut TEST_MAC_POOL.lock().unwrap(),
            DpuSettings::default(),
        ));
        let (_actor, callbacks) =
            bmc_mock::simulated::SimulatedActor::new(CancellationToken::new().drop_guard());
        let (router, _) = bmc_mock::machine_router(
            &machine,
            Arc::new(callbacks),
            "dpu-factory-reset".into(),
            false,
            MachineRouterOptions::default(),
        );
        let writes = Writes::default();
        let (server, url) = serve_https(
            "dpu-factory-reset",
            router.layer(from_fn({
                let writes = writes.clone();
                move |request, next| record_writes(writes.clone(), request, next)
            })),
        );
        let port = url.port().unwrap();
        let env = Env::builder(pool)
            .configure_runtime(move |config| {
                config.machine_state_controller.dpu_wait_time = dpu_wait_time;
            })
            .with_controller_redfish_pool(move |sim, _credentials| {
                Arc::new(DpuBmcPool {
                    endpoint: Endpoint {
                        host: url.host_str().unwrap().to_owned(),
                        port: Some(port),
                        user: None,
                        password: None,
                    },
                    http: libredfish::RedfishClientPool::builder()
                        .danger_accept_invalid_certs()
                        .build()
                        .unwrap(),
                    sim,
                })
            })
            .build()
            .await;
        let domain = env.test_harness.test_domain().await;
        let network = env.test_harness.network_controller();
        let underlay = network.create_underlay_segment(&domain).await;
        network.create_admin_segment(&domain).await;
        let explorer = env.test_harness.default_test_site_explorer();
        let (host, _) = env
            .test_harness
            .managed_host_builder(&explorer, underlay)
            .build()
            .await;
        let dpu = host.dpu(0).machine().await;
        let mut bmc = dpu.status.bmc_info.clone();
        bmc.port = Some(port);
        let mut txn = env.test_harness.db_txn().await;
        db::bmc_metadata::update_bmc_network_into_machine_interfaces(&mut txn, &dpu.id, &mut bmc)
            .await
            .unwrap();
        txn.commit().await.unwrap();
        Self {
            env,
            host,
            writes,
            _server: server,
        }
    }

    fn dpu_id(&self) -> DpuMachineId {
        self.host.dpu(0).id
    }

    async fn start_from(&self, state: DeconfiguringDpuState) {
        self.host
            .advance_state(deconfiguring(self.dpu_id(), state))
            .await;
    }

    async fn state(&self) -> ManagedHostState {
        self.host.host.machine().await.current_state().clone()
    }

    /// Runs one controller iteration and returns the BMC writes it made.
    async fn tick(&mut self) -> Vec<Write> {
        self.writes.lock().unwrap().clear();
        self.env.run_single_iteration_without_requeue().await;
        std::mem::take(&mut *self.writes.lock().unwrap())
    }

    /// Makes the host's current state older, as if `minutes` had passed since it was entered.
    async fn age_state(&self, minutes: i64) {
        let machine = self.host.host.machine().await;
        let entered = chrono::Utc::now() - chrono::Duration::minutes(minutes);
        let version = format!(
            "V{}-T{}",
            machine.state.version.version_nr(),
            entered.timestamp_micros()
        );
        let mut txn = self.env.test_harness.db_txn().await;
        sqlx::query("UPDATE machines SET controller_state_version = $1 WHERE id = $2")
            .bind(version)
            .bind(machine.id.to_string())
            .execute(txn.as_mut())
            .await
            .unwrap();
        txn.commit().await.unwrap();
    }
}

fn deconfiguring(dpu: DpuMachineId, state: DeconfiguringDpuState) -> ManagedHostState {
    ManagedHostState::Decommissioning {
        decommissioning_state: DecommissioningState::DeconfiguringDpus {
            dpu_states: HashMap::from([(dpu, state)]),
        },
    }
}

fn write_to<'a>(writes: &'a [Write], method: &Method, path_suffix: &str) -> Vec<&'a Write> {
    writes
        .iter()
        .filter(|write| write.method == *method && write.path.ends_with(path_suffix))
        .collect()
}

fn assert_factory_reset_requests(writes: &[Write]) {
    // Only the UEFI reset is staged: the libredfish backend cannot stage the storage wipe.
    let bios = write_to(writes, &Method::PATCH, BIOS_SETTINGS);
    assert_eq!(bios.len(), 1, "{writes:?}");
    assert_eq!(bios[0].body, json!({"Attributes": {"ResetEfiVars": true}}));

    let restarts = write_to(writes, &Method::POST, COMPUTER_SYSTEM_RESET);
    assert_eq!(restarts.len(), 1, "{writes:?}");
    let reset_type = restarts[0].body["ResetType"].as_str().unwrap_or_default();
    assert!(reset_type.contains("Restart"), "{writes:?}");
}

#[sqlx_test]
async fn staging_resets_uefi_and_restarts_the_dpu_instead_of_installing_a_bfb(pool: PgPool) {
    let mut fixture = Fixture::new(pool, chrono::Duration::zero()).await;
    fixture
        .start_from(DeconfiguringDpuState::StagingFactoryReset)
        .await;

    let writes = fixture.tick().await;

    assert_factory_reset_requests(&writes);
    assert!(
        writes
            .iter()
            .all(|write| !write.path.contains("UpdateService")),
        "{writes:?}"
    );
    assert_eq!(
        fixture.state().await,
        deconfiguring(
            fixture.dpu_id(),
            DeconfiguringDpuState::WaitingForDpuRestart
        )
    );
}

#[sqlx_test]
async fn storage_wipe_is_skipped_on_libredfish_and_hands_off_to_the_factory_reset(pool: PgPool) {
    let mut fixture = Fixture::new(pool, chrono::Duration::zero()).await;
    fixture
        .start_from(DeconfiguringDpuState::StagingStorageWipe)
        .await;

    // The libredfish backend cannot stage the wipe, so nothing is written to the BMC.
    let writes = fixture.tick().await;

    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(
        fixture.state().await,
        deconfiguring(fixture.dpu_id(), DeconfiguringDpuState::StagingFactoryReset)
    );
}

#[sqlx_test]
async fn persisted_bfb_install_states_resume_at_the_factory_reset(pool: PgPool) {
    let mut fixture = Fixture::new(pool, chrono::Duration::zero()).await;
    for legacy in [
        DeconfiguringDpuState::InstallingBfb,
        DeconfiguringDpuState::WaitForInstallComplete {
            task_id: "tracked-bfb-task".into(),
        },
        DeconfiguringDpuState::WaitingForBootAfterBfbInstall,
    ] {
        fixture.start_from(legacy.clone()).await;

        let writes = fixture.tick().await;

        assert_factory_reset_requests(&writes);
        assert_eq!(
            fixture.state().await,
            deconfiguring(
                fixture.dpu_id(),
                DeconfiguringDpuState::WaitingForDpuRestart
            ),
            "{legacy:?}"
        );
    }
}

#[sqlx_test]
async fn storage_wipe_restart_settles_before_the_dpu_moves_on(pool: PgPool) {
    let mut fixture = Fixture::new(pool, chrono::Duration::minutes(5)).await;
    fixture
        .start_from(DeconfiguringDpuState::WaitingForStorageWipe)
        .await;
    let waiting = deconfiguring(
        fixture.dpu_id(),
        DeconfiguringDpuState::WaitingForStorageWipe,
    );

    let writes = fixture.tick().await;
    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(fixture.state().await, waiting);

    fixture.age_state(6).await;
    let writes = fixture.tick().await;
    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(
        fixture.state().await,
        deconfiguring(fixture.dpu_id(), DeconfiguringDpuState::StagingFactoryReset)
    );
}

#[sqlx_test]
async fn dpu_is_complete_only_after_the_restart_settles(pool: PgPool) {
    let mut fixture = Fixture::new(pool, chrono::Duration::minutes(5)).await;
    fixture
        .start_from(DeconfiguringDpuState::WaitingForDpuRestart)
        .await;
    let waiting = deconfiguring(
        fixture.dpu_id(),
        DeconfiguringDpuState::WaitingForDpuRestart,
    );

    let writes = fixture.tick().await;
    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(fixture.state().await, waiting);

    fixture.age_state(6).await;
    let writes = fixture.tick().await;
    assert!(writes.is_empty(), "{writes:?}");
    assert_eq!(
        fixture.state().await,
        deconfiguring(fixture.dpu_id(), DeconfiguringDpuState::Complete)
    );
}
