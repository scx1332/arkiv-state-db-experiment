//! Small, unpaged range-proof transport.

use super::{Node, Shared, fetch, snapshot, with_node};
use crate::http::json_body;
use crate::value_json::to_json;
use crate::{
    signed::{ErrorCode, Result},
    simulator::{
        light::{VerifiedRequest, resolve as resolve_eq},
        wire::{Identity, REQUEST_CAP, RESPONSE_CAP, hex, number, pack, unhex, unpack},
    },
};
use arkiv_db::proof::{RANGE_PROOF_PROFILE, RangeQuery, RangeRequest, VerifiedRange};
use axum::body::Body;
use serde::{Deserialize, Serialize};
use serde_json::{Value as Json, json};
use std::{ops::Bound, sync::Arc};
use tokio::sync::OwnedSemaphorePermit;

pub(super) const PROFILE: &str = RANGE_PROOF_PROFILE;

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
struct RangeBound {
    value: Json,
    inclusive: bool,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct Query {
    height: String,
    namespace: String,
    attribute: String,
    value_type: String,
    lower: Option<RangeBound>,
    upper: Option<RangeBound>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct CanonicalRequest {
    request: String,
}

fn resolve(identity: &Identity, header: &crate::Header, query: &Query) -> Result<RangeRequest> {
    let anchor = query
        .lower
        .as_ref()
        .or(query.upper.as_ref())
        .ok_or(ErrorCode::InvalidRequest)?;
    let value_request = |bound: &RangeBound| VerifiedRequest {
        height: query.height.clone(),
        namespace: query.namespace.clone(),
        attribute: query.attribute.clone(),
        value_type: query.value_type.clone(),
        value: bound.value.clone(),
        limit: 1,
        cursor: None,
    };
    let selected = resolve_eq(identity, header, &value_request(anchor))?;
    if !selected.query.value.tag().is_ordered() {
        return Err(ErrorCode::UnsupportedProof.into());
    }
    let bound = |value: &Option<RangeBound>| -> Result<Bound<arkiv_db::Value>> {
        match value {
            None => Ok(Bound::Unbounded),
            Some(b) => {
                let value = resolve_eq(identity, header, &value_request(b))?.query.value;
                Ok(if b.inclusive {
                    Bound::Included(value)
                } else {
                    Bound::Excluded(value)
                })
            }
        }
    };
    let request = RangeRequest {
        snapshot: selected.snapshot,
        query: RangeQuery {
            namespace: selected.query.namespace,
            attribute: selected.query.attribute,
            lower: bound(&query.lower)?,
            upper: bound(&query.upper)?,
        },
    };
    request.query.validate()?;
    Ok(request)
}

/// `query/range` on a full node, a detached read (see
/// [`super::super::reads`]): the proof is generated from the pinned state
/// after the node lock is released.
pub(super) async fn proof(rt: Shared, body: Body, admission: OwnedSemaphorePermit) -> Result<Json> {
    let raw: CanonicalRequest = json_body(body, REQUEST_CAP).await?;
    let request: RangeRequest = unpack(&raw.request, 4096)?;
    let admitted = rt.reads.admit()?.describe(|| {
        let bound = |bound: &Bound<arkiv_db::Value>| match bound {
            Bound::Included(value) => json!({"value": to_json(value), "inclusive": true}),
            Bound::Excluded(value) => json!({"value": to_json(value), "inclusive": false}),
            Bound::Unbounded => Json::Null,
        };
        json!({
            "height": request.snapshot.height,
            "namespace": request.query.namespace.ordinal(),
            "attribute": request.query.attribute.as_str(),
            "lower": bound(&request.query.lower),
            "upper": bound(&request.query.upper),
        })
    });
    drop(admission);
    admitted
        .run("query/range", move || {
            let state = {
                let node = rt.read_node()?;
                let Node::Full(host) = &*node else {
                    return Err(ErrorCode::UnsupportedNodeRole.into());
                };
                host.proof_state(&request.snapshot, ErrorCode::InvalidRequest)?
            };
            Ok(json!({"proof":hex(&crate::signed::host::range_proof_bytes(&state, &request)?)}))
        })
        .await
}

/// The light-node range flows: resolve, verify and inspect.
pub(super) async fn handle(
    rt: Shared,
    path: &str,
    body: Body,
    permit: Arc<OwnedSemaphorePermit>,
) -> Result<Json> {
    let inspect = path == "query/range/inspect";
    let query: Query = json_body(body, REQUEST_CAP).await?;
    let (selection, verifying) = (query.clone(), path == "query/range/verified" || inspect);
    let (request, certificate, identity, genesis) = with_node(&rt, &permit, move |node| {
        let certificate = node.certificate(number(&selection.height)?)?;
        if verifying && !matches!(node, Node::Light { .. }) {
            return Err(ErrorCode::UnsupportedNodeRole.into());
        }
        Ok((
            resolve(node.identity(), &certificate.header, &selection)?,
            certificate,
            node.identity().clone(),
            node.genesis().clone(),
        ))
    })
    .await?;
    let header = certificate.header;
    if path == "query/range/resolve" {
        return Ok(json!({"request":pack(&request)}));
    }
    let response: Json = fetch(
        &rt.client,
        rt.peer.as_deref().ok_or(ErrorCode::InvalidRequest)?,
        "/signed/v1/query/range",
        Some(json!({"request":pack(&request)})),
        None,
        RESPONSE_CAP,
    )
    .await?;
    let bytes = unhex(
        response["proof"].as_str().ok_or(ErrorCode::InvalidProof)?,
        if inspect {
            crate::simulator::inspection::INSPECT_PROOF_CAP
        } else {
            (RESPONSE_CAP - 4096) / 2
        },
    )?;
    tokio::task::spawn_blocking(move || {
        let _permit = permit;
        // Verified outside the node lock against the captured header, which
        // the catalog must still hold afterwards.
        let verified = crate::signed::light::verify_range_at(&genesis, &header, &request, &bytes)?;
        if rt.read_node()?.certificate(header.height)?.header != header {
            return Err(ErrorCode::ChainConflict.into());
        }
        let VerifiedRange::Complete(verified) = verified else {
            return Err(ErrorCode::NamespaceNotFound.into());
        };
        let inspection = if inspect {
            let mut caps = crate::simulator::wire::range_proof_limits()?;
            caps.max_proof_bytes = crate::simulator::inspection::INSPECT_PROOF_CAP;
            let (_, trace) = arkiv_db::proof::verify_range_inspected(
                &request,
                &bytes,
                caps,
                genesis.genesis.limits,
            )?;
            Some(trace)
        } else {
            None
        };
        let rows = verified
            .rows
            .into_iter()
            .map(|row| crate::simulator::metadata::record_change(request.query.namespace, row))
            .collect::<Result<Vec<_>>>()?;
        let mut result = json!({
            "verification": "proof verified against authenticated single-proposer header",
            "verificationStatus": {"status": "verified", "profile": PROFILE},
            "identity": identity,
            "query": query,
            "snapshot": snapshot(&header),
            "certificateBytes": pack(&certificate),
            "rows": rows,
            "complete": true,
            "proofProfile": PROFILE,
            "termCount": verified.term_count,
            "postingCount": verified.posting_count,
        });
        if let Some(inspection) = inspection {
            result["canonicalRequest"] = json!(pack(&request));
            result["canonicalProof"] = json!(hex(&bytes));
            result["inspection"] = crate::simulator::inspection::range_json(&request, &inspection);
        }
        Ok(result)
    })
    .await
    .map_err(|_| ErrorCode::StorageUnavailable)?
}
