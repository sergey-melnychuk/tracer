use std::collections::HashMap;

use alloy::{
    consensus::{Transaction, TxEnvelope},
    eips::{BlockNumberOrTag, Typed2718},
    providers::Provider,
    rpc::types::{
        trace::geth::{
            mux::{MuxConfig, MuxFrame},
            CallConfig, DefaultFrame, FlatCallConfig, GethDebugBuiltInTracerType,
            GethDebugTracerConfig, GethDefaultTracingOptions, PreStateConfig,
        },
        BlockTransactions, Header, Transaction as RpcTransaction,
    },
};
use anyhow::Context as AnyhowContext;
use revm::{
    context::{ContextTr, TxEnv},
    database::{AlloyDB, CacheDB, StateBuilder, WrapDatabaseAsync},
    inspector::InspectorEvmTr,
    primitives::{FixedBytes, TxKind, U256},
    Context, ExecuteCommitEvm, ExecuteEvm, InspectEvm, MainBuilder, MainContext,
};
use revm_inspectors::tracing::MuxInspector;
use revm_inspectors::tracing::{TracingInspector, TracingInspectorConfig};

pub type Tx = RpcTransaction<TxEnvelope>;

const CHAIN_ID: u64 = 1;

pub async fn get_latest_block(client: impl Provider) -> anyhow::Result<u64> {
    let block_number = client.get_block_number().await?;
    Ok(block_number)
}

pub async fn get_full_block(
    client: impl Provider,
    block_number: u64,
) -> anyhow::Result<(Header, Vec<Tx>)> {
    let block = client
        .get_block_by_number(BlockNumberOrTag::Number(block_number))
        .full()
        .await?
        .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
    let BlockTransactions::Full(transactions) = block.transactions else {
        anyhow::bail!("Full block expected");
    };
    Ok((block.header, transactions))
}

pub async fn get_full_block_by_hash(
    client: impl Provider,
    block_hash: FixedBytes<32>,
) -> anyhow::Result<(Header, Vec<Tx>)> {
    let block = client
        .get_block_by_hash(block_hash)
        .full()
        .await?
        .ok_or_else(|| anyhow::anyhow!("Block not found"))?;
    let BlockTransactions::Full(transactions) = block.transactions else {
        anyhow::bail!("Full block expected");
    };
    Ok((block.header, transactions))
}

pub async fn run_block(
    client: impl Provider + Clone,
    block_hash: FixedBytes<32>,
) -> anyhow::Result<()> {
    let (header, txs) = get_full_block_by_hash(&client, block_hash).await?;
    let receipts = client
        .get_block_receipts(block_hash.into())
        .await?
        .expect("block receipts");
    assert_eq!(
        txs.len(),
        receipts.len(),
        "Number of txs and receipts must match"
    );

    let block_number = header.number;
    tracing::debug!(
        block = block_number,
        transactions = txs.len(),
        "execute: block ready"
    );

    let block_id = header.parent_hash.into();
    // TODO: use DataProvider (with identifier) as a database instead of AlloyDB
    let state_db = WrapDatabaseAsync::new(AlloyDB::new(client.clone(), block_id))
        .ok_or_else(|| anyhow::anyhow!("Failed to detect Tokio runtime"))?;
    let mut state = StateBuilder::new_with_database(CacheDB::new(state_db)).build();
    let ctx = Context::mainnet()
        .with_db(&mut state)
        .modify_block_chained(|b| {
            // TODO: pick from raw input data
            b.number = U256::from(header.number);
            b.beneficiary = header.beneficiary;
            b.timestamp = U256::from(header.timestamp);
            b.prevrandao = Some(header.mix_hash);
            b.difficulty = header.difficulty;
            b.gas_limit = header.gas_limit;
            b.basefee = header.base_fee_per_gas.unwrap_or_default();
        })
        .modify_cfg_chained(|c| {
            // TODO: pick from raw input data
            c.chain_id = CHAIN_ID;
            // TODO: check if a feature flag must be made default
            //c.disable_base_fee = false;
        });
    let mut evm = ctx.build_mainnet();
    // TODO: add inspector (based on live-tracer)

    // LiveBlockExecutor::setup(inbput).run(block); // TODO: ideal case
    // TODO: pre- / post- block syscalls ?
    // TODO: block finalisation ? (probably no for single-tx blocks)

    // Protocol: tracing is missing atm

    let mut cumulative_gas = 0;
    let mut receipts_cumulative_gas = 0;
    let num_txs = txs.len();
    for (tx, tr) in txs.into_iter().zip(receipts.into_iter()) {
        let index = tx.transaction_index.unwrap_or_default();

        let env = TxEnv::builder()
            .blob_hashes(
                tx.blob_versioned_hashes()
                    .map(|slice| slice.to_vec())
                    .unwrap_or_default(),
            )
            .max_fee_per_gas(tx.max_fee_per_gas())
            .max_fee_per_blob_gas(tx.max_fee_per_blob_gas().unwrap_or_default())
            .authorization_list_signed(
                tx.authorization_list()
                    .map(|slice| slice.to_vec())
                    .unwrap_or_default(),
            )
            .tx_type(Some(tx.ty()))
            .caller(tx.inner.signer())
            .value(tx.value())
            .data(tx.input().to_owned())
            .nonce(tx.nonce())
            .chain_id(Some(CHAIN_ID))
            .gas_limit(tx.gas_limit())
            .gas_price(tx.gas_price().unwrap_or(tx.inner.max_fee_per_gas()))
            .gas_priority_fee(tx.max_priority_fee_per_gas())
            .access_list(tx.access_list().cloned().unwrap_or_default())
            .kind(match tx.to() {
                Some(to_address) => TxKind::Call(to_address),
                None => TxKind::Create,
            })
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build tx env: {e:?}"))
            .with_context(|| format!("tx env: index={index} block={block_number}"))?;

        // TODO: enable per-tx tracing (skip first N-1 txs when N-th is traced)

        let res = evm
            .transact(env.clone())
            .with_context(|| format!("tx run: index={index} block={block_number}"))?;

        if res.result.is_success() {
            evm.commit(res.state.clone());
        }

        if tr.gas_used != res.result.gas_used() {
            tracing::warn!(
                block_number,
                total = num_txs,
                index,
                hash = ?tx.inner.hash(),
                receipt_gas_used = tr.gas_used,
                result_gas_used = res.result.gas_used(),
                gas_diff = tr.gas_used as i64 - res.result.gas_used() as i64,
                "tx gas mismatch"
            );
            println!("{:?} TX raw: {tx:#?}", tx.inner.hash());
            println!("{:?} TX env: {:#?}", tx.inner.hash(), env);
        }

        cumulative_gas += res.result.gas_used();
        receipts_cumulative_gas += tr.gas_used;

        tracing::debug!(?block_hash, block_number, total = num_txs, index, "tx done");
    }

    if receipts_cumulative_gas != header.gas_used {
        let diff = receipts_cumulative_gas as i64 - header.gas_used as i64;
        let ratio = diff as f64 * 100.0 / header.gas_used as f64;
        tracing::warn!(
            "Block {block_number} receipt gas mismatch: expected {} but got {} ({diff} | {ratio:4.2}%)",
            header.gas_used,
            cumulative_gas
        );
    }

    if cumulative_gas != header.gas_used {
        let diff = cumulative_gas as i64 - header.gas_used as i64;
        let ratio = diff as f64 * 100.0 / header.gas_used as f64;
        tracing::error!(
            "Block {block_number} gas mismatch: expected {} but got {} ({diff} | {ratio:4.2}%)",
            header.gas_used,
            cumulative_gas
        );
    }

    if cumulative_gas == header.gas_used && cumulative_gas == receipts_cumulative_gas {
        tracing::info!("Block {block_number}: OK");
    }

    Ok(())
}

pub async fn debug_block(
    client: impl Provider + Clone,
    block_number: u64,
) -> anyhow::Result<Vec<DefaultFrame>> {
    let (header, txs) = get_full_block(&client, block_number).await?;
    tracing::info!(
        block = block_number,
        transactions = txs.len(),
        "debug: block ready"
    );

    let block_id = (header.inner.number - 1).into();
    let state_db = WrapDatabaseAsync::new(AlloyDB::new(client.clone(), block_id))
        .ok_or_else(|| anyhow::anyhow!("Failed to detect Tokio runtime"))?;
    let mut state = StateBuilder::new_with_database(CacheDB::new(state_db)).build();
    let ctx = Context::mainnet()
        .with_db(&mut state)
        .modify_block_chained(|b| {
            b.number = U256::from(header.number);
            b.beneficiary = header.beneficiary;
            b.timestamp = U256::from(header.timestamp);
            b.prevrandao = Some(header.mix_hash);
            b.difficulty = header.difficulty;
            b.gas_limit = header.gas_limit;
            b.basefee = header.base_fee_per_gas.unwrap_or_default();
        })
        .modify_cfg_chained(|c| {
            c.chain_id = CHAIN_ID;
        });
    let evm = ctx.build_mainnet();

    let tracing_config = TracingInspectorConfig::all();
    let mut inspector = TracingInspector::new(tracing_config);
    let mut evm = evm.with_inspector(&mut inspector);

    let num_txs = txs.len();
    let mut ret = Vec::with_capacity(num_txs);
    for tx in txs {
        let index = tx.info().index.unwrap_or_default();
        let env = TxEnv::builder()
            .caller(tx.inner.signer())
            .value(tx.value())
            .data(tx.input().to_owned())
            .nonce(tx.nonce())
            .chain_id(Some(CHAIN_ID))
            .gas_limit(tx.gas_limit())
            .gas_price(tx.gas_price().unwrap_or(tx.inner.max_fee_per_gas()))
            .gas_priority_fee(tx.max_priority_fee_per_gas())
            .access_list(tx.access_list().cloned().unwrap_or_default())
            .kind(match tx.to() {
                Some(to_address) => TxKind::Call(to_address),
                None => TxKind::Create,
            })
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build tx env: {e:?}"))
            .with_context(|| format!("tx env: index={index} block={block_number}"))?;
        let res = evm
            .inspect_tx(env)
            .with_context(|| format!("tx inspect: index={index} block={block_number}"))?;
        evm.commit(res.state.clone());

        let frame = evm
            .inspector()
            .clone()
            .with_transaction_gas_used(res.result.gas_used())
            .geth_builder()
            .geth_traces(
                res.result.gas_used(),
                res.result.output().cloned().unwrap_or_default(),
                GethDefaultTracingOptions::default()
                    .with_enable_memory(true)
                    .with_enable_return_data(true),
            );
        ret.push(frame);
        tracing::info!(
            block = block_number,
            total = num_txs,
            index,
            "debug: tx done"
        );
    }

    Ok(ret)
}

pub async fn trace_block(
    client: impl Provider + Clone,
    block_number: u64,
) -> anyhow::Result<Vec<MuxFrame>> {
    tracing::info!(block = block_number, "trace");
    let (header, txs) = get_full_block(&client, block_number).await?;
    tracing::info!(
        block = block_number,
        transactions = txs.len(),
        "trace: block ready"
    );

    let block_id = (header.inner.number - 1).into();
    let state_db = WrapDatabaseAsync::new(AlloyDB::new(client.clone(), block_id))
        .ok_or_else(|| anyhow::anyhow!("Failed to detect Tokio runtime"))?;
    let mut state = StateBuilder::new_with_database(CacheDB::new(state_db)).build();
    let ctx = Context::mainnet()
        .with_db(&mut state)
        .modify_block_chained(|b| {
            b.number = U256::from(header.number);
            b.beneficiary = header.beneficiary;
            b.timestamp = U256::from(header.timestamp);
            b.prevrandao = Some(header.mix_hash);
            b.difficulty = header.difficulty;
            b.gas_limit = header.gas_limit;
            b.basefee = header.base_fee_per_gas.unwrap_or_default();
        })
        .modify_cfg_chained(|c| {
            c.chain_id = CHAIN_ID;
        });

    let evm = ctx.build_mainnet();

    let mut inspector = {
        let call_config = CallConfig::default().with_log();
        let flatcall_config = FlatCallConfig::default().parity_errors();
        let prestate_config = PreStateConfig {
            diff_mode: Some(true),
            ..Default::default()
        };
        let config = MuxConfig(HashMap::from_iter([
            (
                GethDebugBuiltInTracerType::PreStateTracer,
                Some(GethDebugTracerConfig(serde_json::to_value(
                    prestate_config,
                )?)),
            ),
            (
                GethDebugBuiltInTracerType::CallTracer,
                Some(GethDebugTracerConfig(serde_json::to_value(call_config)?)),
            ),
            (
                GethDebugBuiltInTracerType::FlatCallTracer,
                Some(GethDebugTracerConfig(serde_json::to_value(
                    flatcall_config,
                )?)),
            ),
        ]));
        MuxInspector::try_from_config(config.clone())?
    };
    let mut evm = evm.with_inspector(&mut inspector);

    let num_txs = txs.len();
    let mut ret = Vec::with_capacity(num_txs);
    for tx in txs {
        let index = tx.info().index.unwrap_or_default();
        let env = TxEnv::builder()
            .caller(tx.inner.signer())
            .value(tx.value())
            .data(tx.input().to_owned())
            .nonce(tx.nonce())
            .chain_id(Some(CHAIN_ID))
            .gas_limit(tx.gas_limit())
            .gas_price(tx.gas_price().unwrap_or(tx.inner.max_fee_per_gas()))
            .gas_priority_fee(tx.max_priority_fee_per_gas())
            .access_list(tx.access_list().cloned().unwrap_or_default())
            .kind(match tx.to() {
                Some(to_address) => TxKind::Call(to_address),
                None => TxKind::Create,
            })
            .build()
            .map_err(|e| anyhow::anyhow!("Failed to build tx env: {e:?}"))
            .with_context(|| format!("tx env: index={index} block={block_number}"))?;
        let res = evm
            .inspect_tx(env)
            .with_context(|| format!("tx inspect: index={index} block={block_number}"))?;
        evm.commit(res.state.clone());

        let (ctx, inspector) = evm.ctx_inspector();
        let frame = inspector
            .try_into_mux_frame(&res, ctx.db_ref(), tx.info())
            .with_context(|| format!("tx frame: index={index} block={block_number}"))?;
        ret.push(frame);
        tracing::info!(
            block = block_number,
            total = num_txs,
            index,
            "trace: tx done"
        );
    }

    Ok(ret)
}
