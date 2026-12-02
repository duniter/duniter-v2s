// Copyright 2021 Axiom-Team
//
// This file is part of Duniter-v2S.
//
// Duniter-v2S is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, version 3 of the License.
//
// Duniter-v2S is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with Duniter-v2S. If not, see <https://www.gnu.org/licenses/>.

//! Service and ServiceFactory implementation. Specialized wrapper over substrate service.

#![allow(clippy::result_large_err)]

pub mod client;
mod indexer_batch_sink;

use self::client::{Client, ClientHandle, RuntimeApiCollection};
use crate::{
    endpoint_gossip::{
        DuniterEndpoint, DuniterEndpoints, Peering,
        rpc::state::DuniterPeeringsState,
        well_known_endpoint_types::{RPC, SQUID},
    },
    rpc::DuniterPeeringRpcModuleDeps,
};
use async_io::Timer;
use common_runtime::{Block, Header};
use futures::{Stream, StreamExt};
use log::error;
use sc_client_api::{Backend, client::BlockBackend};
use sc_consensus_grandpa::{FinalityProofProvider, SharedVoterState};
use sc_consensus_manual_seal::{EngineCommand, ManualSealParams, run_manual_seal};
use sc_rpc::SubscriptionTaskExecutor;
use sc_service::{
    Configuration, PartialComponents, TaskManager, WarpSyncConfig, error::Error as ServiceError,
};
use sc_telemetry::{Telemetry, TelemetryWorker};
use sc_transaction_pool_api::TransactionPool;
use sp_consensus_babe::inherents::{BabeCreateInherentDataProviders, InherentDataProvider};
// Some CI jobs compile code paths that call `AuthorityId::from_slice`, which is
// provided by `ByteArray`, while the default clippy target leaves this import unused.
#[allow(unused_imports)]
use sp_core::ByteArray;
use sp_core::H256;
use sp_runtime::traits::BlakeTwo256;
use std::{fs, path::PathBuf, sync::Arc, time::Duration};

#[cfg(not(feature = "runtime-benchmarks"))]
type HostFunctions = sp_io::SubstrateHostFunctions;

#[cfg(feature = "runtime-benchmarks")]
type HostFunctions = (
    sp_io::SubstrateHostFunctions,
    frame_benchmarking::benchmarking::HostFunctions,
);

#[cfg(not(feature = "runtime-benchmarks"))]
type BenchmarkHostFunctions = ();

#[cfg(feature = "runtime-benchmarks")]
type BenchmarkHostFunctions = frame_benchmarking::benchmarking::HostFunctions;

// Allow to use native Runtime for debugging/development purposes
#[cfg(feature = "native")]
type FullClient<RuntimeApi, Executor> =
    sc_service::TFullClient<Block, RuntimeApi, sc_executor::NativeElseWasmExecutor<Executor>>;
// By default, WASM only Runtime
#[cfg(not(feature = "native"))]
type FullClient<RuntimeApi, Executor> =
    sc_service::TFullClient<Block, RuntimeApi, sc_executor::WasmExecutor<Executor>>;

type FullBackend = sc_service::TFullBackend<Block>;
type FullSelectChain = sc_consensus::LongestChain<FullBackend, Block>;

pub mod runtime_executor {
    use crate::service::{BenchmarkHostFunctions, HostFunctions};
    #[cfg(feature = "g1")]
    pub use g1_runtime as runtime;
    #[cfg(feature = "gtest")]
    pub use gtest_runtime as runtime;

    use sc_executor::sp_wasm_interface::{Function, HostFunctionRegistry};

    pub struct Executor;
    impl sc_executor::NativeExecutionDispatch for Executor {
        type ExtendHostFunctions = BenchmarkHostFunctions;

        fn dispatch(method: &str, data: &[u8]) -> Option<Vec<u8>> {
            runtime::api::dispatch(method, data)
        }

        fn native_version() -> sc_executor::NativeVersion {
            runtime::native_version()
        }
    }
    impl sc_executor::sp_wasm_interface::HostFunctions for Executor {
        fn host_functions() -> Vec<&'static dyn Function> {
            HostFunctions::host_functions()
        }

        fn register_static<T>(registry: &mut T) -> Result<(), T::Error>
        where
            T: HostFunctionRegistry,
        {
            HostFunctions::register_static(registry)
        }
    }
}
///
/// The minimum period of blocks on which justifications will be
/// imported and generated.
const GRANDPA_JUSTIFICATION_PERIOD: u32 = 512;

#[cfg(feature = "g1")]
const DEFAULT_WARP_CHECKPOINT_JSON: &str = include_str!("../specs/g1-checkpoint.json");
#[cfg(feature = "g1")]
const DEFAULT_WARP_CHECKPOINT_NAME: &str = "g1";

#[cfg(all(feature = "gtest", not(feature = "g1")))]
const DEFAULT_WARP_CHECKPOINT_JSON: &str = include_str!("../specs/gtest-checkpoint.json");
#[cfg(all(feature = "gtest", not(feature = "g1")))]
const DEFAULT_WARP_CHECKPOINT_NAME: &str = "gtest";

#[cfg(not(any(feature = "g1", feature = "gtest")))]
compile_error!("One of the features g1 or gtest must be enabled.");

#[cfg(feature = "gtest")]
fn gtest_grandpa_hard_forks() -> Vec<sc_consensus_grandpa::AuthoritySetHardFork<Block>> {
    fn authority_id(hex: &str) -> sp_consensus_grandpa::AuthorityId {
        sp_consensus_grandpa::AuthorityId::from_slice(&array_bytes::hex2array_unchecked::<_, 32>(
            hex,
        ))
        .expect("gtest GRANDPA hard fork authority is statically defined; qed")
    }

    fn authorities(authority_ids: &[&str]) -> sp_consensus_grandpa::AuthorityList {
        authority_ids
            .iter()
            .map(|hex| (authority_id(hex.trim_start_matches("0x")), 1))
            .collect()
    }

    fn hard_fork(
        set_id: u64,
        hash: &str,
        number: u32,
        authority_ids: &[&str],
        last_finalized: Option<u32>,
    ) -> sc_consensus_grandpa::AuthoritySetHardFork<Block> {
        sc_consensus_grandpa::AuthoritySetHardFork {
            set_id,
            block: (
                H256::from(array_bytes::hex2array_unchecked::<_, 32>(
                    hash.trim_start_matches("0x"),
                )),
                number,
            ),
            authorities: authorities(authority_ids),
            last_finalized,
        }
    }

    vec![hard_fork(
        115,
        "0x275b7296dab9ab0d925b4a835f919f0272cb68dc5ee44a658cceb1f84bc4d02f",
        2_188_261,
        &[
            "0x10c3f8cd9768029be7e32f125031d8540c1e8d9d8af54ab104fabf12e7291e8a",
            "0x8760a45a6b359b30ddc3aa9a160f41e4d6d3a72a5eacef7cfaf00285757cc9b1",
            "0xfd823b99be9106836fd685c1a8716b108aff80bf5220114498f224d29d06a95f",
            "0x92eea3f0194c2c53e07015bb642f2ea00196e48b730b964a7dacbdf465119951",
            "0xc4be7d48526f5bfa4c3427fca551abdcf45e90e9a750bfaccac1b60635218e67",
            "0x40bebbf11d0cfad19a65fd0756994d16c53d0bed57067cbdf0c764df5853704b",
        ],
        Some(2_119_795),
    )]
}

fn grandpa_hard_forks(
    _config: &Configuration,
) -> Vec<sc_consensus_grandpa::AuthoritySetHardFork<Block>> {
    #[cfg(feature = "gtest")]
    if _config.chain_spec.id() == "gtest" {
        return gtest_grandpa_hard_forks();
    }

    Vec::new()
}

fn load_checkpoint_from_file(path: PathBuf) -> Result<Header, ServiceError> {
    let bytes = fs::read(path)?;
    serde_json::from_slice(&bytes).map_err(|e| {
        ServiceError::from(format!(
            "failed to decode warp checkpoint header from file: {e}"
        ))
    })
}

fn load_indexer_batch_sink_token(
    options: &crate::cli::DuniterConfigExtension,
) -> Result<Option<String>, ServiceError> {
    let token = if let Some(path) = &options.indexer_batch_sink_token_file {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            let mode = fs::metadata(path)?.permissions().mode();
            if mode & 0o077 != 0 {
                return Err(ServiceError::from(format!(
                    "indexer batch sink token file {} must not be readable or writable by group/others",
                    path.display()
                )));
            }
        }
        Some(fs::read_to_string(path)?)
    } else {
        std::env::var(&options.indexer_batch_sink_token_env).ok()
    };

    token
        .map(|value| {
            let trimmed = value.trim();
            if trimmed.is_empty() {
                Err(ServiceError::from(
                    "indexer batch sink authentication token must not be empty",
                ))
            } else {
                Ok(trimmed.to_owned())
            }
        })
        .transpose()
}

fn build_warp_sync_config(
    duniter_options: &crate::cli::DuniterConfigExtension,
    network_provider: Arc<sc_consensus_grandpa::warp_proof::NetworkProvider<Block, FullBackend>>,
) -> Result<WarpSyncConfig<Block>, ServiceError> {
    if duniter_options.no_checkpoint {
        return Ok(WarpSyncConfig::WithProvider(network_provider));
    }

    if let Some(warp_checkpoint_path) = &duniter_options.warp_checkpoint_header {
        return Ok(WarpSyncConfig::WithTarget(load_checkpoint_from_file(
            warp_checkpoint_path.clone(),
        )?));
    }

    let checkpoint = serde_json::from_slice::<Header>(DEFAULT_WARP_CHECKPOINT_JSON.as_bytes())
        .map_err(|e| {
            ServiceError::from(format!(
                "failed to decode embedded warp checkpoint for network {DEFAULT_WARP_CHECKPOINT_NAME}: {e}"
            ))
        })?;

    if checkpoint.parent_hash == Default::default() {
        return Ok(WarpSyncConfig::WithProvider(network_provider));
    }

    Ok(WarpSyncConfig::WithTarget(checkpoint))
}

#[derive(Debug)]
pub enum RuntimeType {
    G1,
    GTest,
}

/// Builds a new object suitable for chain operations.
#[allow(clippy::type_complexity)]
pub fn new_chain_ops(
    config: &Configuration,
    manual_consensus: bool,
) -> Result<
    (
        Arc<Client>,
        Arc<FullBackend>,
        sc_consensus::BasicQueue<Block>,
        TaskManager,
    ),
    ServiceError,
> {
    let (
        PartialComponents {
            client,
            backend,
            import_queue,
            task_manager,
            ..
        },
        _duniter_config,
    ) = new_partial::<runtime_executor::runtime::RuntimeApi, runtime_executor::Executor>(
        config,
        manual_consensus,
        Default::default(),
    )?;
    Ok((
        Arc::new(Client::Client(client)),
        backend,
        import_queue,
        task_manager,
    ))
}

type FullGrandpaBlockImport<RuntimeApi, Executor> = sc_consensus_grandpa::GrandpaBlockImport<
    FullBackend,
    Block,
    FullClient<RuntimeApi, Executor>,
    FullSelectChain,
>;

type FullIndexerBlockImport<RuntimeApi, Executor> = indexer_batch_sink::IndexerBlockImport<
    RuntimeApi,
    Executor,
    FullGrandpaBlockImport<RuntimeApi, Executor>,
>;

type FullBabeBlockImport<RuntimeApi, Executor> = sc_consensus_babe::BabeBlockImport<
    Block,
    FullClient<RuntimeApi, Executor>,
    FullIndexerBlockImport<RuntimeApi, Executor>,
    BabeCreateInherentDataProviders<Block>,
    FullSelectChain,
>;

/// Same as [`sc_service::new_wasm_executor`], with an optional persistent wasmtime cache.
fn new_wasm_executor<H: sc_executor::HostFunctions>(
    config: &sc_service::config::ExecutorConfiguration,
    wasmtime_cache_path: Option<&std::path::Path>,
) -> sc_executor::WasmExecutor<H> {
    use sc_executor::{DEFAULT_HEAP_ALLOC_STRATEGY, HeapAllocStrategy};

    let strategy = config
        .default_heap_pages
        .map_or(DEFAULT_HEAP_ALLOC_STRATEGY, |p| HeapAllocStrategy::Static {
            extra_pages: p as _,
        });
    let mut builder = sc_executor::WasmExecutor::<H>::builder()
        .with_execution_method(config.wasm_method)
        .with_onchain_heap_alloc_strategy(strategy)
        .with_offchain_heap_alloc_strategy(strategy)
        .with_max_runtime_instances(config.max_runtime_instances)
        .with_runtime_cache_size(config.runtime_cache_size);
    if let Some(path) = wasmtime_cache_path {
        log::info!("💾 Wasmtime compilation cache: {}", path.display());
        builder = builder.with_cache_path(path);
    }
    builder.build()
}

#[allow(clippy::type_complexity)]
pub fn new_partial<RuntimeApi, Executor>(
    config: &Configuration,
    consensus_manual: bool,
    duniter_options: crate::cli::DuniterConfigExtension,
) -> Result<
    (
        sc_service::PartialComponents<
            FullClient<RuntimeApi, Executor>,
            FullBackend,
            FullSelectChain,
            sc_consensus::DefaultImportQueue<Block>,
            sc_transaction_pool::TransactionPoolWrapper<Block, FullClient<RuntimeApi, Executor>>,
            (
                FullBabeBlockImport<RuntimeApi, Executor>,
                sc_consensus_babe::BabeLink<Block>,
                Option<sc_consensus_babe::BabeWorkerHandle<Block>>,
                sc_consensus_grandpa::LinkHalf<
                    Block,
                    FullClient<RuntimeApi, Executor>,
                    FullSelectChain,
                >,
                Option<Telemetry>,
                Option<indexer_batch_sink::SegmentedBatchJournal>,
            ),
        >,
        crate::cli::DuniterConfigExtension,
    ),
    ServiceError,
>
where
    RuntimeApi: sp_api::ConstructRuntimeApi<Block, FullClient<RuntimeApi, Executor>>
        + Send
        + Sync
        + 'static,
    RuntimeApi::RuntimeApi: RuntimeApiCollection,
    Executor: sc_executor::NativeExecutionDispatch + 'static,
    Executor: sc_executor::sp_wasm_interface::HostFunctions + 'static,
{
    if duniter_options.indexer_batch_sink_url.is_some()
        && config.network.sync_mode != sc_network::config::SyncMode::Full
    {
        return Err(ServiceError::from(
            "--indexer-batch-sink-url requires --sync full so every block is executed from genesis",
        ));
    }
    if duniter_options.indexer_batch_sink_url.is_some() {
        let minimum = indexer_batch_sink::GROUP_COMMIT_BLOCKS;
        if !indexer_pruning_supports_recovery(
            config.state_pruning.as_ref(),
            config.blocks_pruning,
            minimum,
        ) {
            return Err(ServiceError::from(format!(
                "--indexer-batch-sink-url uses a {minimum}-block group-commit window and requires explicit --state-pruning and --blocks-pruning values that retain at least {minimum} finalized blocks"
            )));
        }
    }

    let telemetry = config
        .telemetry_endpoints
        .clone()
        .filter(|x| !x.is_empty())
        .map(|endpoints| -> Result<_, sc_telemetry::Error> {
            let worker = TelemetryWorker::new(16)?;
            let telemetry = worker.handle().new_telemetry(endpoints);
            Ok((worker, telemetry))
        })
        .transpose()?;

    let wasm_executor = new_wasm_executor(
        &config.executor,
        duniter_options.wasmtime_cache_path.as_deref(),
    );
    #[cfg(feature = "native")]
    #[allow(deprecated)]
    let executor = sc_executor::NativeElseWasmExecutor::new_with_wasm_executor(wasm_executor);
    #[cfg(not(feature = "native"))]
    let executor = wasm_executor;

    let (client, backend, keystore_container, task_manager) =
        sc_service::new_full_parts::<Block, RuntimeApi, _>(
            config,
            telemetry.as_ref().map(|(_, telemetry)| telemetry.handle()),
            executor,
            vec![],
        )?;
    let client = Arc::new(client);

    let telemetry = telemetry.map(|(worker, telemetry)| {
        task_manager
            .spawn_handle()
            .spawn("telemetry", None, worker.run());
        telemetry
    });

    let select_chain = sc_consensus::LongestChain::new(backend.clone());

    let transaction_pool = Arc::from(
        sc_transaction_pool::Builder::new(
            task_manager.spawn_essential_handle(),
            client.clone(),
            config.role.is_authority().into(),
        )
        .with_options(config.transaction_pool.clone())
        .with_prometheus(config.prometheus_registry())
        .build(),
    );

    let client_ = client.clone();
    let (grandpa_block_import, grandpa_link) =
        sc_consensus_grandpa::block_import_with_authority_set_hard_forks(
            client.clone(),
            GRANDPA_JUSTIFICATION_PERIOD,
            &(client_ as Arc<_>),
            select_chain.clone(),
            grandpa_hard_forks(config),
            telemetry.as_ref().map(|x| x.handle()),
        )?;

    let justification_import = grandpa_block_import.clone();

    let babe_config = sc_consensus_babe::configuration(&*client)?;
    let slot_duration = babe_config.slot_duration();
    let import_cidp_client = client.clone();
    let indexer_store_dir = duniter_options.indexer_batch_sink_url.as_ref().map(|_| {
        config
            .base_path
            .config_dir(config.chain_spec.id())
            .join("indexer-batch-sink")
    });
    let indexer_journal = indexer_store_dir
        .map(|dir| indexer_batch_sink::SegmentedBatchJournal::new(dir.join("journal")))
        .transpose()
        .map_err(ServiceError::from)?;
    let genesis_hash = client
        .block_hash(0)
        .ok()
        .flatten()
        .expect("Genesis block exists after creating full client parts; qed");
    let indexer_block_import = indexer_batch_sink::IndexerBlockImport::new(
        grandpa_block_import,
        client.clone(),
        indexer_journal.clone(),
        config.chain_spec.id().to_owned(),
        genesis_hash,
    )
    .map_err(ServiceError::from)?;

    let (babe_block_import, babe_link) = sc_consensus_babe::block_import(
        babe_config,
        indexer_block_import,
        client.clone(),
        Arc::new(move |_, ()| {
            let import_cidp_client = import_cidp_client.clone();
            async move {
                // In manual-seal/dev mode, blocks are authored with a slot-based
                // timestamp (see the manual-seal `create_inherent_data_providers`
                // below) that runs ahead of wall-clock time when many blocks are
                // sealed in a row. The BABE block import now checks inherents on
                // every imported block, so the reference timestamp used here must
                // mirror that slot-based timestamp, otherwise the runtime rejects
                // the block as "too far in the future". On a regular node we keep
                // using the system clock.
                let timestamp = if consensus_manual {
                    let slot_timestamp =
                        sc_consensus_manual_seal::consensus::timestamp::SlotTimestampProvider::new_babe(
                            import_cidp_client.clone(),
                        )
                        .map_err(|err| {
                            Box::<dyn std::error::Error + Send + Sync>::from(format!("{err:?}"))
                        })?;
                    sp_timestamp::InherentDataProvider::new(slot_timestamp.timestamp())
                } else {
                    sp_timestamp::InherentDataProvider::from_system_time()
                };
                let slot = InherentDataProvider::from_timestamp_and_slot_duration(
                    *timestamp,
                    slot_duration,
                );
                Ok::<_, Box<dyn std::error::Error + Send + Sync>>((slot, timestamp))
            }
        }) as BabeCreateInherentDataProviders<Block>,
        select_chain.clone(),
        sc_transaction_pool_api::OffchainTransactionPoolFactory::new(transaction_pool.clone()),
    )?;

    let (import_queue, babe_worker_handle) = if consensus_manual {
        let import_queue = sc_consensus_manual_seal::import_queue(
            Box::new(babe_block_import.clone()),
            &task_manager.spawn_essential_handle(),
            config.prometheus_registry(),
        );
        (import_queue, None)
    } else {
        let slot_duration = babe_link.config().slot_duration();
        let (queue, handle) =
            sc_consensus_babe::import_queue(sc_consensus_babe::ImportQueueParams {
                link: babe_link.clone(),
                block_import: babe_block_import.clone(),
                justification_import: Some(Box::new(justification_import)),
                client: client.clone(),
                slot_duration,
                spawner: &task_manager.spawn_essential_handle(),
                registry: config.prometheus_registry(),
                telemetry: telemetry.as_ref().map(|x| x.handle()),
            })?;

        (queue, Some(handle))
    };

    Ok((
        sc_service::PartialComponents {
            client,
            backend,
            task_manager,
            import_queue,
            keystore_container,
            select_chain,
            transaction_pool,
            other: (
                babe_block_import,
                babe_link,
                babe_worker_handle,
                grandpa_link,
                telemetry,
                indexer_journal,
            ),
        },
        duniter_options,
    ))
}

fn indexer_pruning_supports_recovery(
    state: Option<&sc_service::PruningMode>,
    blocks: sc_service::BlocksPruning,
    minimum: u32,
) -> bool {
    let blocks_ok = match blocks {
        sc_service::BlocksPruning::KeepAll | sc_service::BlocksPruning::KeepFinalized => true,
        sc_service::BlocksPruning::Some(retained) => retained >= minimum,
    };
    let states_ok = match state {
        None => false,
        Some(sc_service::PruningMode::ArchiveAll | sc_service::PruningMode::ArchiveCanonical) => {
            true
        }
        Some(sc_service::PruningMode::Constrained(constraints)) => constraints
            .max_blocks
            .is_some_and(|retained| retained >= minimum),
    };
    blocks_ok && states_ok
}

/// Builds a new service for a full client.
pub fn new_full<
    RuntimeApi,
    Executor,
    N: sc_network::NetworkBackend<Block, <Block as sp_runtime::traits::Block>::Hash>,
>(
    config: Configuration,
    sealing: crate::cli::Sealing,
    duniter_options: crate::cli::DuniterConfigExtension,
) -> Result<TaskManager, ServiceError>
where
    RuntimeApi: sp_api::ConstructRuntimeApi<Block, FullClient<RuntimeApi, Executor>>
        + Send
        + Sync
        + 'static,
    RuntimeApi::RuntimeApi: RuntimeApiCollection,
    Executor: sc_executor::NativeExecutionDispatch + 'static,
    Executor: sc_executor::sp_wasm_interface::HostFunctions + 'static,
{
    let indexer_batch_sink_token = load_indexer_batch_sink_token(&duniter_options)?;
    let (
        sc_service::PartialComponents {
            client,
            backend,
            mut task_manager,
            import_queue,
            keystore_container,
            select_chain,
            transaction_pool,
            other:
                (
                    block_import,
                    babe_link,
                    babe_worker_handle,
                    grandpa_link,
                    mut telemetry,
                    indexer_journal,
                ),
        },
        duniter_options,
    ) = new_partial::<RuntimeApi, Executor>(
        &config,
        sealing.is_manual_consensus(),
        duniter_options,
    )?;

    // genesis hash used in protocol names
    let genesis_hash = client
        .block_hash(0)
        .ok()
        .flatten()
        .expect("Genesis block exists; qed");

    // shared network config
    let mut net_config = sc_network::config::FullNetworkConfiguration::<
        Block,
        <Block as sp_runtime::traits::Block>::Hash,
        N,
    >::new(&config.network, config.prometheus_registry().cloned());
    let metrics = N::register_notification_metrics(config.prometheus_registry());
    let peer_store_handle = net_config.peer_store_handle();

    // grandpa network config
    let grandpa_protocol_name =
        sc_consensus_grandpa::protocol_standard_name(&genesis_hash, &config.chain_spec);
    let (grandpa_protocol_config, grandpa_notification_service) =
        sc_consensus_grandpa::grandpa_peers_set_config::<_, N>(
            grandpa_protocol_name.clone(),
            metrics.clone(),
            peer_store_handle.clone(),
        );
    net_config.add_notification_protocol(grandpa_protocol_config);

    let (duniter_peering_params, duniter_peering_config) =
        crate::endpoint_gossip::DuniterPeeringParams::new::<_, Block, N>(
            genesis_hash,
            config.chain_spec.fork_id(),
            metrics.clone(),
            Arc::clone(&peer_store_handle),
        );
    net_config.add_notification_protocol(duniter_peering_config);

    // warp sync network provider
    let grandpa_hard_forks = grandpa_hard_forks(&config);
    let warp_sync = Arc::new(sc_consensus_grandpa::warp_proof::NetworkProvider::new(
        backend.clone(),
        grandpa_link.shared_authority_set().clone(),
        grandpa_hard_forks,
    ));
    let warp_sync_config = if duniter_options.indexer_batch_sink_url.is_some() {
        // A complete raw-storage history requires executing every block from genesis. Warp/state
        // sync imports a snapshot and therefore cannot provide the intervening storage changes.
        None
    } else {
        Some(build_warp_sync_config(
            &duniter_options,
            Arc::clone(&warp_sync),
        )?)
    };

    // build network service from params
    let (network, system_rpc_tx, tx_handler_controller, sync_service) =
        sc_service::build_network(sc_service::BuildNetworkParams {
            config: &config,
            net_config,
            client: client.clone(),
            transaction_pool: transaction_pool.clone(),
            spawn_handle: task_manager.spawn_handle(),
            spawn_essential_handle: task_manager.spawn_essential_handle(),
            import_queue,
            block_announce_validator_builder: None,
            warp_sync_config,
            block_relay: None,
            metrics,
        })?;

    if config.trie_cache_maximum_size.is_some()
        || cfg!(all(target_os = "linux", target_env = "gnu"))
    {
        use sc_client_api::HeaderBackend;
        let client = client.clone();
        task_manager.spawn_handle().spawn(
            "post-sync-memory-reclamation",
            None,
            crate::memory::watch_sync(
                sync_service.clone(),
                move || client.info().best_number,
                backend.clone(),
            ),
        );
    }

    // aliases
    let role = config.role;
    let indexer_requires_network_sync_target =
        matches!(config.chain_spec.chain_type(), sc_service::ChainType::Live);
    let force_authoring = config.force_authoring;
    let backoff_authoring_blocks: Option<()> = None;
    let name = config.network.node_name.clone();
    let enable_grandpa = !config.disable_grandpa;
    let prometheus_registry = config.prometheus_registry().cloned();

    if config.offchain_worker.enabled {
        use futures::FutureExt;

        task_manager.spawn_handle().spawn(
            "offchain-workers-runner",
            "offchain-work",
            sc_offchain::OffchainWorkers::new(sc_offchain::OffchainWorkerOptions {
                runtime_api_provider: client.clone(),
                keystore: Some(keystore_container.keystore()),
                offchain_db: backend.offchain_storage(),
                transaction_pool: Some(
                    sc_transaction_pool_api::OffchainTransactionPoolFactory::new(
                        transaction_pool.clone(),
                    ),
                ),
                network_provider: Arc::new(network.clone()),
                is_validator: role.is_authority(),
                enable_http_requests: false,
                custom_extensions: move |_| vec![],
            })?
            .run(client.clone(), task_manager.spawn_handle())
            .boxed(),
        );
    }

    let mut command_sink_opt = None;
    if role.is_authority() {
        let distance_dir = config
            .base_path
            .config_dir(config.chain_spec.id())
            .join("distance");

        let proposer_factory = sc_basic_authorship::ProposerFactory::new(
            task_manager.spawn_handle(),
            client.clone(),
            transaction_pool.clone(),
            prometheus_registry.as_ref(),
            telemetry.as_ref().map(|x| x.handle()),
        );

        let keystore_ptr = keystore_container.keystore();
        let client = client.clone();

        if sealing.is_manual_consensus() {
            let commands_stream: Box<dyn Stream<Item = EngineCommand<H256>> + Send + Sync + Unpin> =
                match sealing {
                    crate::cli::Sealing::Instant => {
                        Box::new(
                            // This bit cribbed from the implementation of instant seal.
                            transaction_pool.import_notification_stream().map(|_| {
                                EngineCommand::SealNewBlock {
                                    create_empty: false,
                                    finalize: true,
                                    parent_hash: None,
                                    sender: None,
                                }
                            }),
                        )
                    }
                    crate::cli::Sealing::Manual => {
                        let (sink, stream) = futures::channel::mpsc::channel(1000);
                        // Keep a reference to the other end of the channel. It goes to the RPC.
                        command_sink_opt = Some(sink);
                        Box::new(stream)
                    }
                    crate::cli::Sealing::Interval(millis) => Box::new(StreamExt::map(
                        Timer::interval(Duration::from_millis(millis)),
                        |_| EngineCommand::SealNewBlock {
                            create_empty: true,
                            finalize: true,
                            parent_hash: None,
                            sender: None,
                        },
                    )),
                    crate::cli::Sealing::Production => unreachable!(),
                };

            let babe_consensus_data_provider =
                sc_consensus_manual_seal::consensus::babe::BabeConsensusDataProvider::new(
                    client.clone(),
                    keystore_container.keystore(),
                    babe_link.epoch_changes().clone(),
                    vec![(
                        sp_consensus_babe::AuthorityId::from(
                            sp_keyring::sr25519::Keyring::Alice.public(),
                        ),
                        1000,
                    )],
                )
                .expect("failed to create BabeConsensusDataProvider");

            task_manager.spawn_essential_handle().spawn_blocking(
                "manual-seal",
                Some("block-authoring"),
                run_manual_seal(ManualSealParams {
                    block_import,
                    env: proposer_factory,
                    client: client.clone(),
                    pool: transaction_pool.clone(),
                    commands_stream,
                    select_chain: select_chain.clone(),
                    consensus_data_provider: Some(Box::new(babe_consensus_data_provider)),
                    create_inherent_data_providers: move |parent, _| {
                        let client = client.clone();
                        let distance_dir = distance_dir.clone();
                        let babe_owner_keys =
                            std::sync::Arc::new(sp_keystore::Keystore::sr25519_public_keys(
                                keystore_ptr.as_ref(),
                                sp_runtime::KeyTypeId(*b"babe"),
                            ));
                        async move {
                            let timestamp =
                                sc_consensus_manual_seal::consensus::timestamp::SlotTimestampProvider::new_babe(
                                    client.clone(),
                                )
                                .map_err(|err| format!("{err:?}"))?;
                            let babe = InherentDataProvider::new(
                                timestamp.slot(),
                            );
                            let distance =
                                dc_distance::create_distance_inherent_data_provider::<
                                    Block,
                                    FullClient<RuntimeApi, Executor>,
                                    FullBackend,
                                >(
                                    &*client, parent, distance_dir, &babe_owner_keys.clone()
                                );
                            Ok((timestamp, babe, distance))
                        }
                    },
                }),
            );
        } else {
            let slot_duration = babe_link.config().slot_duration();
            let babe_config = sc_consensus_babe::BabeParams {
                keystore: keystore_container.keystore(),
                client: client.clone(),
                select_chain: select_chain.clone(),
                block_import,
                env: proposer_factory,
                sync_oracle: sync_service.clone(),
                justification_sync_link: sync_service.clone(),
                create_inherent_data_providers: move |parent, ()| {
                    // This closure is called during each block generation.

                    let client = client.clone();
                    let distance_dir = distance_dir.clone();
                    let babe_owner_keys =
                        std::sync::Arc::new(sp_keystore::Keystore::sr25519_public_keys(
                            keystore_ptr.as_ref(),
                            sp_runtime::KeyTypeId(*b"babe"),
                        ));

                    async move {
                        let timestamp = sp_timestamp::InherentDataProvider::from_system_time();

                        let slot = InherentDataProvider::from_timestamp_and_slot_duration(
                            *timestamp,
                            slot_duration,
                        );

                        let storage_proof =
                            sp_transaction_storage_proof::registration::new_data_provider(
                                &*client, &parent, 0u32,
                            )?;

                        let distance = dc_distance::create_distance_inherent_data_provider::<
                            Block,
                            FullClient<RuntimeApi, Executor>,
                            FullBackend,
                        >(
                            &*client, parent, distance_dir, &babe_owner_keys.clone()
                        );

                        Ok((slot, timestamp, storage_proof, distance))
                    }
                },
                force_authoring,
                backoff_authoring_blocks,
                babe_link,
                block_proposal_slot_portion: sc_consensus_babe::SlotProportion::new(2f32 / 3f32),
                max_block_proposal_slot_portion: None,
                telemetry: telemetry.as_ref().map(|x| x.handle()),
            };
            let babe = sc_consensus_babe::start_babe(babe_config)?;

            // the BABE authoring task is considered essential, i.e. if it
            // fails we take down the service with it.
            task_manager.spawn_essential_handle().spawn_blocking(
                "babe-proposer",
                Some("block-authoring"),
                babe,
            );
        }
    }

    let justification_stream = grandpa_link.justification_stream();
    let shared_authority_set = grandpa_link.shared_authority_set().clone();
    let shared_voter_state = SharedVoterState::empty();
    let finality_proof_provider =
        FinalityProofProvider::new_for_service(backend.clone(), Some(shared_authority_set.clone()));
    let shared_duniter_peerings_state = DuniterPeeringsState::empty();

    let rpc_extensions_builder = {
        let client = client.clone();
        let pool = transaction_pool.clone();
        let select_chain = select_chain;
        let keystore = keystore_container.keystore().clone();
        let babe_deps = babe_worker_handle.map(|babe_worker_handle| crate::rpc::BabeDeps {
            babe_worker_handle,
            keystore: keystore.clone(),
        });
        let rpc_setup = shared_voter_state.clone();
        let state_clone = shared_duniter_peerings_state.clone();

        Box::new(
            move |subscription_task_executor: SubscriptionTaskExecutor| {
                let grandpa_deps = crate::rpc::GrandpaDeps {
                    shared_voter_state: rpc_setup.clone(),
                    shared_authority_set: shared_authority_set.clone(),
                    justification_stream: justification_stream.clone(),
                    subscription_executor: subscription_task_executor.clone(),
                    finality_provider: finality_proof_provider.clone(),
                };
                let endpoint_gossip_deps = DuniterPeeringRpcModuleDeps {
                    state: state_clone.clone(),
                };

                let deps = crate::rpc::FullDeps {
                    client: client.clone(),
                    pool: pool.clone(),
                    select_chain: select_chain.clone(),
                    babe: babe_deps.clone(),
                    grandpa: grandpa_deps,
                    duniter_peering: endpoint_gossip_deps,
                    command_sink_opt: command_sink_opt.clone(),
                };

                crate::rpc::create_full(deps).map_err(Into::into)
            },
        )
    };

    let indexer_chain_id = config.chain_spec.id().to_owned();
    let _rpc_handlers = sc_service::spawn_tasks(sc_service::SpawnTasksParams {
        config,
        backend,
        network: network.clone(),
        sync_service: sync_service.clone(),
        client: client.clone(),
        keystore: keystore_container.keystore(),
        task_manager: &mut task_manager,
        transaction_pool: transaction_pool.clone(),
        rpc_builder: rpc_extensions_builder,
        system_rpc_tx,
        tx_handler_controller,
        telemetry: telemetry.as_mut(),
        tracing_execute_block: None,
    })?;

    if let Some(indexer_batch_sink_url) = duniter_options.indexer_batch_sink_url.clone() {
        indexer_batch_sink::spawn::<RuntimeApi, Executor>(
            task_manager.spawn_handle(),
            client.clone(),
            sync_service.clone(),
            indexer_batch_sink::BatchSinkConfig {
                requires_network_sync_target: indexer_requires_network_sync_target,
                base_url: indexer_batch_sink_url,
                token: indexer_batch_sink_token,
                max_queue_len: duniter_options.indexer_batch_sink_max_queue_len,
                chain_id: indexer_chain_id,
                genesis_hash,
            },
            indexer_journal.expect("indexer journal exists when sink URL is configured; qed"),
        )?;
    }

    // if the node isn't actively participating in consensus then it doesn't
    // need a keystore, regardless of which protocol we use below.
    let keystore = if role.is_authority() {
        Some(keystore_container.keystore())
    } else {
        None
    };

    let grandpa_config = sc_consensus_grandpa::Config {
        gossip_duration: Duration::from_millis(333),
        justification_generation_period: GRANDPA_JUSTIFICATION_PERIOD,
        name: Some(name),
        observer_enabled: false,
        keystore,
        local_role: role,
        telemetry: telemetry.as_ref().map(|x| x.handle()),
        protocol_name: grandpa_protocol_name,
    };

    if enable_grandpa {
        // start the full GRANDPA voter
        // NOTE: non-authorities could run the GRANDPA observer protocol, but at
        // this point the full voter should provide better guarantees of block
        // and vote data availability than the observer. The observer has not
        // been tested extensively yet and having most nodes in a network run it
        // could lead to finality stalls.
        let grandpa_config = sc_consensus_grandpa::GrandpaParams {
            config: grandpa_config,
            link: grandpa_link,
            sync: sync_service.clone(),
            network: network.clone(),
            voting_rule: sc_consensus_grandpa::VotingRulesBuilder::default().build(),
            prometheus_registry,
            shared_voter_state,
            telemetry: telemetry.as_ref().map(|x| x.handle()),
            notification_service: grandpa_notification_service,
            offchain_tx_pool_factory: sc_transaction_pool_api::OffchainTransactionPoolFactory::new(
                transaction_pool.clone(),
            ),
        };

        // the GRANDPA voter task is considered infallible, i.e.
        // if it fails we take down the service with it.
        task_manager.spawn_essential_handle().spawn_blocking(
            "grandpa-voter",
            None,
            sc_consensus_grandpa::run_grandpa_voter(grandpa_config)?,
        );
    }

    // Get the endpoint list from file first
    let mut duniter_endpoints: DuniterEndpoints = match duniter_options.public_endpoints {
        None => DuniterEndpoints::truncate_from(vec![]),
        Some(path) => fs::read_to_string(path)
            .map(|s| {
                serde_json::from_str::<Peering>(&s).expect("Failed to parse Duniter endpoints")
            })
            .map(|p| p.endpoints)
            .expect("Failed to read Duniter endpoints"),
    };
    // Then add through the specific options
    if let Some(rpc_endoint) = duniter_options.public_rpc
        && duniter_endpoints
            .try_push(DuniterEndpoint {
                protocol: RPC.into(),
                address: rpc_endoint,
            })
            .is_err()
    {
        error!("Could not add RPC endpoint, too much endpoints already");
    }
    if let Some(squid_endoint) = duniter_options.public_squid
        && duniter_endpoints
            .try_push(DuniterEndpoint {
                protocol: SQUID.into(),
                address: squid_endoint,
            })
            .is_err()
    {
        error!("Could not add SQUID endpoint, too much endpoints already");
    }

    task_manager.spawn_handle().spawn_blocking(
        "duniter-endpoint-gossip-handler",
        Some("networking"),
        crate::endpoint_gossip::handler::build::<Block, _>(
            duniter_peering_params.notification_service,
            network.clone(),
            shared_duniter_peerings_state.listen(),
            None, // We don't send command for now
            duniter_endpoints,
        )
        .run(),
    );

    log::info!("***** Duniter has fully started *****");

    Ok(task_manager)
}

/// Reverts the node state down to at most the last finalized block.
///
/// In particular this reverts:
/// - Low level Babe and Grandpa consensus data.
pub fn revert_backend(
    client: Arc<Client>,
    backend: Arc<FullBackend>,
    blocks: common_runtime::BlockNumber,
) -> sc_cli::Result<()> {
    // Revert Substrate consensus related components
    client.execute_with(RevertConsensus { blocks, backend })?;
    Ok(())
}

pub(super) struct RevertConsensus {
    blocks: common_runtime::BlockNumber,
    backend: Arc<FullBackend>,
}

impl client::ExecuteWithClient for RevertConsensus {
    type Output = sp_blockchain::Result<()>;

    fn execute_with_client<Client, Api, Backend>(self, client: Arc<Client>) -> Self::Output
    where
        Backend: sc_client_api::Backend<Block>,
        Backend::State: sc_client_api::StateBackend<BlakeTwo256>,
        Api: RuntimeApiCollection,
        Client: client::AbstractClient<Block, Backend, Api = Api> + 'static,
    {
        // Revert consensus-related components.
        // The operations are not correlated, thus call order is not relevant.
        sc_consensus_babe::revert(client.clone(), self.backend, self.blocks)?;
        sc_consensus_grandpa::revert(client, self.blocks)?;
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[test]
    fn indexer_group_commit_requires_explicit_sufficient_pruning() {
        let minimum = indexer_batch_sink::GROUP_COMMIT_BLOCKS;
        assert!(!indexer_pruning_supports_recovery(
            None,
            sc_service::BlocksPruning::KeepFinalized,
            minimum,
        ));
        assert!(!indexer_pruning_supports_recovery(
            Some(&sc_service::PruningMode::blocks_pruning(minimum - 1)),
            sc_service::BlocksPruning::KeepFinalized,
            minimum,
        ));
        assert!(!indexer_pruning_supports_recovery(
            Some(&sc_service::PruningMode::blocks_pruning(minimum)),
            sc_service::BlocksPruning::Some(minimum - 1),
            minimum,
        ));
        assert!(indexer_pruning_supports_recovery(
            Some(&sc_service::PruningMode::blocks_pruning(minimum)),
            sc_service::BlocksPruning::Some(minimum),
            minimum,
        ));
        assert!(indexer_pruning_supports_recovery(
            Some(&sc_service::PruningMode::ArchiveCanonical),
            sc_service::BlocksPruning::KeepFinalized,
            minimum,
        ));
    }

    #[test]
    fn indexer_sink_token_file_is_trimmed() {
        let path = std::env::temp_dir().join(format!(
            "duniter-indexer-token-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let mut file = fs::File::create(&path).expect("create token file");
        file.write_all(b"  sink-secret\n")
            .expect("write token file");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;

            file.set_permissions(fs::Permissions::from_mode(0o600))
                .expect("secure token file");
        }
        drop(file);

        let options = crate::cli::DuniterConfigExtension {
            indexer_batch_sink_token_file: Some(path.clone()),
            ..Default::default()
        };
        assert_eq!(
            load_indexer_batch_sink_token(&options).expect("load token"),
            Some("sink-secret".to_owned())
        );
        fs::remove_file(path).expect("remove token file");
    }

    #[cfg(unix)]
    #[test]
    fn indexer_sink_token_file_rejects_group_access() {
        use std::os::unix::fs::PermissionsExt;

        let path = std::env::temp_dir().join(format!(
            "duniter-indexer-insecure-token-{}-{}",
            std::process::id(),
            std::thread::current().name().unwrap_or("test")
        ));
        let mut file = fs::File::create(&path).expect("create token file");
        file.write_all(b"sink-secret").expect("write token file");
        file.set_permissions(fs::Permissions::from_mode(0o640))
            .expect("set insecure token file mode");
        drop(file);

        let options = crate::cli::DuniterConfigExtension {
            indexer_batch_sink_token_file: Some(path.clone()),
            ..Default::default()
        };
        let error = load_indexer_batch_sink_token(&options)
            .expect_err("group-readable token file must be rejected");
        assert!(error.to_string().contains("group/others"));
        fs::remove_file(path).expect("remove token file");
    }
}

#[cfg(all(feature = "g1", feature = "gtest"))]
compile_error!("The g1 and gtest node features are mutually exclusive.");
