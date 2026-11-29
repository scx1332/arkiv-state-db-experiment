//! Bounded complete equality pages (`eq-page-v1`) and unpaged ordered ranges
//! ([`RANGE_PROOF_PROFILE`]).
//!
//! The verifier takes only caller-selected block identity, local limits,
//! prior verified continuation and untrusted bytes. It has no engine,
//! loader, clock or network. The caller authenticates the selected header
//! and supplies its exact state root. Completeness is relative to that
//! state's authenticated index and the execution invariant that the index
//! describes the live rows; this is not an execution or consensus proof.
//!
//! Every equality page carries the entire posting set. Read accounting is
//! version 4 for these proof APIs; the write and read rules of
//! [`MODEL_VERSION`](crate::MODEL_VERSION) are unchanged.
//! See `docs/eq-proof-charges.md` for charges and conservative reservations.

use std::fmt;

mod range;
pub(crate) use range::generate_range;
pub use range::{
    InspectedRangeInterval, InspectedRangeLeaf, InspectedRangePosting, RANGE_PROOF_PROFILE,
    RangeInspection, RangeProofLimits, RangeQuery, RangeRequest, VerifiedRange, VerifiedRangeRows,
    verify_range, verify_range_inspected,
};

use arkiv_db_trie::{KeyRange, MemoryOnly, MerkleMap, Probe, TrieKey, TrieValue, walk};

use crate::{
    B256, Budget, Cell, CellKind, CellName, Decode, DecodeError, Decoder, Encode, Encoder, Limits,
    NamespaceId, OperationClass as Op, Outcome, Receipt, ReceiptKind, RecordId, RecordKey,
    Rejection, Row, StateHeader, TypeTag, Value, digest, encode,
    layout::{Catalog, Member, NamespaceState, Posting, PostingMap, StoredRecord, TermKey},
    meter::Meter,
    nodes::{Loader, NamespaceLoaders, Nodes},
};

/// Wire/profile version.
pub const PROOF_VERSION: u32 = crate::LAYOUT_VERSION;
/// Read-only counting rules used by this API.
pub const PROOF_READ_MODEL: u32 = 4;

/// One supported positive equality expression. Ordering and full-row
/// projection are fixed by this profile's two terminal `01` tags.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EqQuery {
    pub namespace: NamespaceId,
    pub attribute: CellName,
    pub value: Value,
}

impl EqQuery {
    pub fn digest(&self) -> B256 {
        digest("arkiv/eq-query/v1", &encode(self))
    }

    fn validate(&self, limits: Limits) -> Result<(), ProofError> {
        if !self.value.tag().is_indexable() {
            return Err(ProofError::UnsupportedProof);
        }
        if matches!(self.value, Value::Str(_))
            && self.value.encoded_len() > limits.indexed_value_len()
        {
            return Err(ProofError::InvalidRequest);
        }
        Ok(())
    }
}

impl Encode for EqQuery {
    fn encode_to(&self, e: &mut Encoder) {
        e.u32(PROOF_VERSION);
        e.put(&self.namespace);
        e.put(&self.attribute);
        e.put(&self.value);
        e.u8(1);
        e.u8(1);
    }
}
impl Decode for EqQuery {
    const MIN_ENCODED_LEN: usize = 4 + 8 + 5 + 2 + 2;
    fn decode_from(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        version(d, "EqQueryV1")?;
        let query = Self {
            namespace: d.get()?,
            attribute: d.get()?,
            value: bounded_value(d, Value::INDEXED_LEN_CEILING)?,
        };
        if !query.value.tag().is_indexable() || d.u8()? != 1 || d.u8()? != 1 {
            return Err(invalid_codec("unsupported equality profile"));
        }
        Ok(query)
    }
}

/// Stable block identity. No process-local snapshot id appears on the wire.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SnapshotRef {
    pub genesis_hash: B256,
    pub height: u64,
    pub block_hash: B256,
    pub state_root: B256,
}
impl Encode for SnapshotRef {
    fn encode_to(&self, e: &mut Encoder) {
        e.u32(PROOF_VERSION);
        e.put(&self.genesis_hash);
        e.u64(self.height);
        e.put(&self.block_hash);
        e.put(&self.state_root);
    }
}
impl Decode for SnapshotRef {
    const MIN_ENCODED_LEN: usize = 108;
    fn decode_from(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        version(d, "SnapshotRefV1")?;
        Ok(Self {
            genesis_hash: d.get()?,
            height: d.u64()?,
            block_hash: d.get()?,
            state_root: d.get()?,
        })
    }
}

/// Untrusted wire cursor. Possessing one does not authorize skipping pages.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EqCursor {
    pub snapshot: SnapshotRef,
    pub query_digest: B256,
    pub last_id: RecordId,
}
impl Encode for EqCursor {
    fn encode_to(&self, e: &mut Encoder) {
        e.u32(PROOF_VERSION);
        e.put(&self.snapshot);
        e.put(&self.query_digest);
        e.put(&self.last_id);
    }
}
impl Decode for EqCursor {
    const MIN_ENCODED_LEN: usize = 152;
    fn decode_from(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        version(d, "CursorV1")?;
        Ok(Self {
            snapshot: d.get()?,
            query_digest: d.get()?,
            last_id: d.get()?,
        })
    }
}

/// Request identity comes from the caller's accepted header and query.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EqRequest {
    pub snapshot: SnapshotRef,
    pub query: EqQuery,
    pub limit: u32,
    pub continuation: Option<EqCursor>,
}
impl Encode for EqRequest {
    fn encode_to(&self, e: &mut Encoder) {
        e.put(&self.snapshot);
        e.put(&self.query);
        e.u32(self.limit);
        e.put(&self.continuation);
    }
}
impl Decode for EqRequest {
    const MIN_ENCODED_LEN: usize = SnapshotRef::MIN_ENCODED_LEN + EqQuery::MIN_ENCODED_LEN + 5;
    fn decode_from(d: &mut Decoder<'_>) -> Result<Self, DecodeError> {
        Ok(Self {
            snapshot: d.get()?,
            query: d.get()?,
            limit: d.u32()?,
            continuation: d.get()?,
        })
    }
}

/// Local admission/resource policy. Fields can be tightened by a caller.
/// Work and allocation are conservative cumulative upper bounds, not
/// measurements of allocator residency or CPU time.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ProofLimits {
    pub max_posting_ids: usize,
    pub max_page_rows: usize,
    pub max_proof_bytes: usize,
    pub max_nodes: usize,
    pub max_verification_work: u64,
    pub max_allocated_bytes: usize,
}
impl Default for ProofLimits {
    fn default() -> Self {
        Self {
            max_posting_ids: 4096,
            max_page_rows: 64,
            max_proof_bytes: 8 * 1024 * 1024,
            max_nodes: 8192,
            max_verification_work: 128 * 1024 * 1024,
            max_allocated_bytes: 128 * 1024 * 1024,
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ProofError {
    UnsupportedVersion,
    UnsupportedProof,
    InvalidRequest,
    CursorMismatch,
    ProofLimitExceeded,
    BudgetExceeded,
    StorageUnavailable,
    InvalidProof,
}
impl fmt::Display for ProofError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{self:?}")
    }
}
impl std::error::Error for ProofError {}
impl From<DecodeError> for ProofError {
    fn from(error: DecodeError) -> Self {
        if matches!(error, DecodeError::UnsupportedVersion { .. }) {
            Self::UnsupportedVersion
        } else {
            Self::InvalidProof
        }
    }
}
impl From<Rejection> for ProofError {
    fn from(_: Rejection) -> Self {
        Self::BudgetExceeded
    }
}

/// Successful service output. Receipt is advisory local accounting.
#[derive(Clone, Debug)]
pub struct GeneratedProof {
    pub bytes: Vec<u8>,
    pub receipt: Receipt,
    pub posting_count: usize,
    pub supplied_nodes: usize,
}

/// Only a successful nonterminal verified page can construct this token.
/// It deliberately implements neither Decode nor a public constructor.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedContinuation(EqCursor);
impl VerifiedContinuation {
    pub fn cursor(&self) -> &EqCursor {
        &self.0
    }
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct VerifiedPage {
    pub rows: Vec<Row>,
    pub next: Option<VerifiedContinuation>,
    pub posting_count: usize,
}
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum VerifiedEq {
    /// Authenticated catalog absence: surface as NamespaceNotFound.
    NamespaceAbsent,
    Page(VerifiedPage),
}

/// A verified point path in one specific engine map.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedMapPath {
    pub map: crate::MapKind,
    pub record_id: Option<RecordId>,
    pub root: B256,
    pub key: Vec<u8>,
    pub supplied_nodes: usize,
    pub trace: arkiv_db_trie::VerifiedPath,
}

/// Posting completeness uses reconstruction from ALL ordered ids, not point
/// paths. The authenticated term leaf supplies the root and entry count.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InspectedPostingSet {
    pub authenticated_root: Option<B256>,
    pub reconstructed_root: B256,
    pub ids: Vec<RecordId>,
    pub selected_ids: Vec<RecordId>,
}

/// Details from the exact witness accepted by the complete Eq verifier.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct EqInspection {
    pub state_header: StateHeader,
    pub namespace: Option<crate::NamespaceRoots>,
    pub point_paths: Vec<InspectedMapPath>,
    pub posting_set: Option<InspectedPostingSet>,
}

#[derive(Default)]
struct InspectionCollector {
    state_header: Option<StateHeader>,
    namespace: Option<crate::NamespaceRoots>,
    point_paths: Vec<InspectedMapPath>,
    posting_set: Option<InspectedPostingSet>,
}

fn invalid_codec(reason: &'static str) -> DecodeError {
    DecodeError::Invalid {
        kind: "eq-page-v1",
        reason,
    }
}
fn version(d: &mut Decoder<'_>, kind: &'static str) -> Result<(), DecodeError> {
    let version = d.u32()?;
    if version != PROOF_VERSION {
        return Err(DecodeError::UnsupportedVersion { kind, version });
    }
    Ok(())
}
fn bounded_value(d: &mut Decoder<'_>, max: usize) -> Result<Value, DecodeError> {
    let tag = d.u8()?;
    let tag = TypeTag::from_id(tag).ok_or(DecodeError::UnknownTag { kind: "Value", tag })?;
    // Check a variable length before copying any string/bytes.
    if tag.width().is_none() {
        let mut peek = d.clone();
        if usize::try_from(peek.u32()?).map_or(true, |len| len > max) {
            return Err(invalid_codec("value exceeds local limit"));
        }
    }
    crate::codec::decode_payload(tag, d)
}
fn validate_request(
    request: &EqRequest,
    caps: ProofLimits,
    limits: Limits,
) -> Result<(), ProofError> {
    request.query.validate(limits)?;
    if request.limit == 0 || request.limit as usize > caps.max_page_rows.min(limits.max_page) {
        return Err(ProofError::InvalidRequest);
    }
    if let Some(cursor) = &request.continuation
        && (cursor.snapshot != request.snapshot || cursor.query_digest != request.query.digest())
    {
        return Err(ProofError::CursorMismatch);
    }
    Ok(())
}
fn next_cursor(request: &EqRequest, last_id: RecordId) -> EqCursor {
    EqCursor {
        snapshot: request.snapshot.clone(),
        query_digest: request.query.digest(),
        last_id,
    }
}
fn page_slice<'a>(
    ids: &'a [RecordId],
    request: &EqRequest,
) -> Result<(&'a [RecordId], Option<EqCursor>), ProofError> {
    let start = match &request.continuation {
        None => 0,
        Some(cursor) => {
            ids.binary_search(&cursor.last_id)
                .map_err(|_| ProofError::CursorMismatch)?
                + 1
        }
    };
    if request.continuation.is_some() && start == ids.len() {
        return Err(ProofError::CursorMismatch);
    }
    let end = start.saturating_add(request.limit as usize).min(ids.len());
    let selected = &ids[start..end];
    let next = if end < ids.len() {
        Some(next_cursor(
            request,
            *selected.last().ok_or(ProofError::InvalidProof)?,
        ))
    } else {
        None
    };
    Ok((selected, next))
}

// Maximum canonical node encodings of the metadata maps (catalog, keys,
// terms): a bucket of up to `W` bytes of entries is the largest node, and
// term keys are the longest keys (see `arkiv_db_trie::max_node_len`).
const META_NODE_BYTES: usize = arkiv_db_trie::max_node_len(<TermKey as TrieKey>::MAX_LEN);
// The largest node that can hold inline nodes: a branch (at most 540 bytes)
// or an extension (at most the key's nibbles and a reference: 588 bytes for
// the longest term keys).
const INLINE_HOLDER_BYTES: usize = 1024;
const _: () = assert!(<TermKey as TrieKey>::MAX_LEN + 40 <= INLINE_HOLDER_BYTES);
fn row_node_bound(limits: Limits) -> Result<usize, ProofError> {
    limits
        .max_cells
        .min(64)
        .checked_mul(
            limits
                .max_payload_len()
                .max(32)
                .checked_add(CellName::MAX_LEN + 12)
                .ok_or(ProofError::ProofLimitExceeded)?,
        )
        .and_then(|n| n.checked_add(128))
        .map(|n| n.max(META_NODE_BYTES))
        .ok_or(ProofError::ProofLimitExceeded)
}

/// Resource meter used before decoding/reservation, walks and reconstruction.
struct VerifyMeter {
    caps: ProofLimits,
    work: u64,
    allocated: usize,
    nodes: usize,
}
impl VerifyMeter {
    fn new(caps: ProofLimits) -> Self {
        Self {
            caps,
            work: 0,
            allocated: 0,
            nodes: 0,
        }
    }
    fn work(&mut self, units: usize) -> Result<(), ProofError> {
        self.work = self
            .work
            .checked_add(units as u64)
            .ok_or(ProofError::BudgetExceeded)?;
        if self.work > self.caps.max_verification_work {
            return Err(ProofError::BudgetExceeded);
        }
        Ok(())
    }
    fn allocate(&mut self, bytes: usize) -> Result<(), ProofError> {
        self.allocated = self
            .allocated
            .checked_add(bytes)
            .ok_or(ProofError::ProofLimitExceeded)?;
        if self.allocated > self.caps.max_allocated_bytes {
            return Err(ProofError::ProofLimitExceeded);
        }
        Ok(())
    }
}
fn bounded_count(d: &mut Decoder<'_>, cap: usize, min_bytes: usize) -> Result<usize, ProofError> {
    let n = d.length()?;
    if n > cap {
        return Err(ProofError::ProofLimitExceeded);
    }
    if n > d.remaining() / min_bytes {
        return Err(ProofError::InvalidProof);
    }
    Ok(n)
}
fn read_path<'a>(
    d: &mut Decoder<'a>,
    structural: usize,
    max_node: usize,
    meter: &mut VerifyMeter,
) -> Result<Vec<&'a [u8]>, ProofError> {
    let n = bounded_count(d, structural, 4)?;
    meter.nodes = meter
        .nodes
        .checked_add(n)
        .ok_or(ProofError::ProofLimitExceeded)?;
    if meter.nodes > meter.caps.max_nodes {
        return Err(ProofError::ProofLimitExceeded);
    }
    meter.allocate(n * size_of::<&[u8]>())?;
    // Inline nodes are visited too. Fixed key lengths bound the complete
    // traversal, regardless of how many nodes are supplied on the wire.
    meter.work(structural * 1024)?;
    let mut path = Vec::with_capacity(n);
    for _ in 0..n {
        let node = d.bytes()?;
        if node.len() > max_node {
            return Err(ProofError::ProofLimitExceeded);
        }
        meter.work(
            node.len()
                .checked_mul(3)
                .ok_or(ProofError::BudgetExceeded)?,
        )?;
        // walk copies the terminal value; account before entering it.
        meter.allocate(node.len())?;
        path.push(node);
    }
    Ok(path)
}
fn proven(
    root: B256,
    key: &[u8],
    path: &[&[u8]],
    map: crate::MapKind,
    record_id: Option<RecordId>,
    inspection: &mut Option<&mut InspectionCollector>,
    meter: &mut VerifyMeter,
) -> Result<Option<Vec<u8>>, ProofError> {
    if let Some(inspection) = inspection.as_deref_mut() {
        // Reserve trace copies, child references and inline descendants before
        // entering the walker. Key lengths bound all visited inline nodes.
        let wire_bytes = path
            .iter()
            .try_fold(0usize, |n, bytes| n.checked_add(bytes.len()))
            .ok_or(ProofError::ProofLimitExceeded)?;
        let reserve = wire_bytes
            .checked_mul(4)
            .and_then(|n| n.checked_add((key.len() * 2 + 1) * 2048))
            .ok_or(ProofError::ProofLimitExceeded)?;
        meter.allocate(reserve)?;
        meter.work(reserve)?;
        let (value, trace) =
            arkiv_db_trie::inspect_path(root, key, path).map_err(|_| ProofError::InvalidProof)?;
        inspection.point_paths.push(InspectedMapPath {
            map,
            record_id,
            root,
            key: key.to_vec(),
            supplied_nodes: path.len(),
            trace,
        });
        Ok(value)
    } else {
        walk(root, key, path).map_err(|_| ProofError::InvalidProof)
    }
}
fn decode_row(
    bytes: &[u8],
    id: RecordId,
    (attribute, value): (&CellName, &Value),
    limits: Limits,
    meter: &mut VerifyMeter,
) -> Result<Row, ProofError> {
    meter.work(bytes.len())?;
    let mut d = Decoder::new(bytes);
    let key: RecordKey = d.get()?;
    let n = bounded_count(&mut d, limits.max_cells.min(64), 8)?;
    meter.allocate(n * size_of::<(CellName, Cell)>() + bytes.len())?;
    let mut cells = Vec::with_capacity(n);
    for _ in 0..n {
        let name: CellName = d.get()?;
        let kind: CellKind = d.get()?;
        let value = bounded_value(&mut d, limits.max_payload_len())?;
        if cells.last().is_some_and(|(previous, _)| previous >= &name) {
            return Err(ProofError::InvalidProof);
        }
        if kind == CellKind::Attribute
            && (!value.tag().is_indexable()
                || (matches!(value, Value::Str(_))
                    && value.encoded_len() > limits.indexed_value_len()))
        {
            return Err(ProofError::InvalidProof);
        }
        cells.push((name, Cell { kind, value }));
    }
    d.finish()?;
    if !cells
        .iter()
        .any(|(name, cell)| name == attribute && cell.is_attribute() && &cell.value == value)
    {
        return Err(ProofError::InvalidProof);
    }
    Ok(Row {
        id,
        key: Some(key),
        cells,
    })
}

/// Read the catalog path and return the namespace it proves, if any.
fn proven_namespace(
    d: &mut Decoder<'_>,
    header: &StateHeader,
    id: NamespaceId,
    inspection: &mut Option<&mut InspectionCollector>,
    meter: &mut VerifyMeter,
) -> Result<Option<NamespaceState>, ProofError> {
    // At most 2·8 + 1 nodes, and the value object of the catalog value.
    let path = read_path(d, 18, META_NODE_BYTES, meter)?;
    let leaf = proven(
        header.catalog_root,
        &id.to_bytes(),
        &path,
        crate::MapKind::Catalog,
        None,
        inspection,
        meter,
    )?;
    let Some(leaf) = leaf else {
        return Ok(None);
    };
    let namespace = NamespaceState::decode(&leaf).map_err(|_| ProofError::InvalidProof)?;
    if namespace.descriptor.id != id {
        return Err(ProofError::InvalidProof);
    }
    if let Some(inspection) = inspection.as_deref_mut() {
        inspection.namespace = Some(namespace.roots());
    }
    Ok(Some(namespace))
}

/// Read `count` strictly ascending posting ids, passing each to `visit`, and
/// return the root of the posting map they form.
fn rebuilt_posting_root(
    d: &mut Decoder<'_>,
    count: usize,
    meter: &mut VerifyMeter,
    mut visit: impl FnMut(RecordId) -> Result<(), ProofError>,
) -> Result<B256, ProofError> {
    let mut rebuilt = PostingMap::new();
    let mut last = None;
    for _ in 0..count {
        let id: RecordId = d.get()?;
        if last.is_some_and(|last| last >= id) {
            return Err(ProofError::InvalidProof);
        }
        visit(id)?;
        // At most 17 nodes of a posting path, with conservative encoding,
        // hashing and node allocation capacity reserved before insertion.
        meter.work(17 * 1024)?;
        meter.allocate(17 * 1024)?;
        rebuilt = rebuilt
            .insert(&id, Member, &MemoryOnly, &mut Probe::new())
            .map_err(|_| ProofError::InvalidProof)?
            .0;
        last = Some(id);
    }
    Ok(rebuilt.root_hash())
}

/// Read the row `id` and its key binding, and check that the row carries the
/// attribute `term`.
fn verified_row(
    d: &mut Decoder<'_>,
    namespace: &NamespaceState,
    id: RecordId,
    term: (&CellName, &Value),
    limits: Limits,
    inspection: &mut Option<&mut InspectionCollector>,
    meter: &mut VerifyMeter,
) -> Result<Row, ProofError> {
    if d.get::<RecordId>()? != id {
        return Err(ProofError::InvalidProof);
    }
    // At most 2·8 + 1 nodes, and the row's value object.
    let path = read_path(d, 18, row_node_bound(limits)?, meter)?;
    let leaf = proven(
        namespace.typed.rows.root_hash(),
        &id.ordinal().to_be_bytes(),
        &path,
        crate::MapKind::Rows,
        Some(id),
        inspection,
        meter,
    )?
    .ok_or(ProofError::InvalidProof)?;
    let row = decode_row(&leaf, id, term, limits, meter)?;
    let key = row.key.as_ref().ok_or(ProofError::InvalidProof)?;
    // Key-binding values (8 bytes) are always inline: no value object.
    let path = read_path(d, 67, META_NODE_BYTES, meter)?;
    let binding = proven(
        namespace.typed.keys.root_hash(),
        &TrieKey::encode(key),
        &path,
        crate::MapKind::Keys,
        Some(id),
        inspection,
        meter,
    )?
    .ok_or(ProofError::InvalidProof)?;
    if crate::decode_exact::<RecordId>(&binding)? != id {
        return Err(ProofError::InvalidProof);
    }
    Ok(row)
}

/// Verify one complete page. The caller must derive `request.snapshot`
/// from its accepted authenticated header, never from this response.
/// Continuation is accepted only when identical to `previous`, a token
/// returned by this verifier from a prior nonterminal page.
pub fn verify_eq(
    request: &EqRequest,
    previous: Option<&VerifiedContinuation>,
    bytes: &[u8],
    caps: ProofLimits,
    limits: Limits,
) -> Result<VerifiedEq, ProofError> {
    verify_eq_inner(request, previous, bytes, caps, limits, None)
}

/// Verify the entire equality witness and return inspection data only after
/// all cryptographic, row-binding, completeness and continuation checks pass.
/// Trace allocations and work also consume the caller's `ProofLimits`.
pub fn verify_eq_inspected(
    request: &EqRequest,
    previous: Option<&VerifiedContinuation>,
    bytes: &[u8],
    caps: ProofLimits,
    limits: Limits,
) -> Result<(VerifiedEq, EqInspection), ProofError> {
    let mut inspection = InspectionCollector::default();
    let verified = verify_eq_inner(
        request,
        previous,
        bytes,
        caps,
        limits,
        Some(&mut inspection),
    )?;
    Ok((
        verified,
        EqInspection {
            state_header: inspection.state_header.ok_or(ProofError::InvalidProof)?,
            namespace: inspection.namespace,
            point_paths: inspection.point_paths,
            posting_set: inspection.posting_set,
        },
    ))
}

fn verify_eq_inner(
    request: &EqRequest,
    previous: Option<&VerifiedContinuation>,
    bytes: &[u8],
    caps: ProofLimits,
    limits: Limits,
    mut inspection: Option<&mut InspectionCollector>,
) -> Result<VerifiedEq, ProofError> {
    validate_request(request, caps, limits)?;
    if request.continuation.as_ref() != previous.map(VerifiedContinuation::cursor) {
        return Err(ProofError::CursorMismatch);
    }
    if bytes.len() > caps.max_proof_bytes {
        return Err(ProofError::ProofLimitExceeded);
    }
    let mut meter = VerifyMeter::new(caps);
    meter.work(bytes.len())?;
    let mut d = Decoder::new(bytes);
    version(&mut d, "ProofResponseV1")?;
    let snapshot: SnapshotRef = d.get()?;
    let query_digest: B256 = d.get()?;
    if snapshot != request.snapshot || query_digest != request.query.digest() {
        return Err(ProofError::InvalidProof);
    }
    let tag = d.u8()?;
    if tag != 1 && tag != 2 {
        return Err(ProofError::InvalidProof);
    }
    let header: StateHeader = d.get()?;
    if header.root() != request.snapshot.state_root {
        return Err(ProofError::InvalidProof);
    }
    if let Some(inspection) = inspection.as_deref_mut() {
        inspection.state_header = Some(header.clone());
    }
    let namespace = proven_namespace(
        &mut d,
        &header,
        request.query.namespace,
        &mut inspection,
        &mut meter,
    )?;
    if tag == 1 {
        d.finish()?;
        if namespace.is_some() || request.continuation.is_some() {
            return Err(ProofError::InvalidProof);
        }
        return Ok(VerifiedEq::NamespaceAbsent);
    }
    let namespace = namespace.ok_or(ProofError::InvalidProof)?;
    let term_key = TermKey::value(&request.query.attribute, &request.query.value);
    // A term path visits at most `2 · L + 1` nodes for the instance's
    // longest term key `L` (term values are always inline).
    let term_path = read_path(
        &mut d,
        2 * TermKey::max_len_for(&limits) + 1,
        META_NODE_BYTES,
        &mut meter,
    )?;
    let term = proven(
        namespace.typed.terms.root_hash(),
        &TrieKey::encode(&term_key),
        &term_path,
        crate::MapKind::Terms,
        None,
        &mut inspection,
        &mut meter,
    )?;
    let posting = term
        .as_deref()
        .map(Posting::decode)
        .transpose()
        .map_err(|_| ProofError::InvalidProof)?;
    if posting
        .as_ref()
        .is_some_and(|p| p.0.len() > caps.max_posting_ids as u64)
    {
        return Err(ProofError::ProofLimitExceeded);
    }
    let count = bounded_count(&mut d, caps.max_posting_ids, 8)?;
    if posting.as_ref().map_or(0, |p| p.0.len()) != count as u64 {
        return Err(ProofError::InvalidProof);
    }
    meter.allocate(count * size_of::<RecordId>())?;
    let mut ids = Vec::with_capacity(count);
    let rebuilt_root = rebuilt_posting_root(&mut d, count, &mut meter, |id| {
        ids.push(id);
        Ok(())
    })?;
    if let Some(posting) = &posting
        && rebuilt_root != posting.0.root_hash()
    {
        return Err(ProofError::InvalidProof);
    }
    let (expected, next) = page_slice(&ids, request)?;
    if let Some(inspection) = inspection.as_deref_mut() {
        meter.allocate((ids.len() + expected.len()) * size_of::<RecordId>())?;
        inspection.posting_set = Some(InspectedPostingSet {
            authenticated_root: posting.as_ref().map(|p| p.0.root_hash()),
            reconstructed_root: rebuilt_root,
            ids: ids.clone(),
            selected_ids: expected.to_vec(),
        });
    }
    let rows_count = bounded_count(&mut d, caps.max_page_rows.min(limits.max_page), 16)?;
    if rows_count != expected.len() {
        return Err(ProofError::InvalidProof);
    }
    meter.allocate(rows_count * size_of::<Row>())?;
    let mut rows = Vec::with_capacity(rows_count);
    for &id in expected {
        rows.push(verified_row(
            &mut d,
            &namespace,
            id,
            (&request.query.attribute, &request.query.value),
            limits,
            &mut inspection,
            &mut meter,
        )?);
    }
    let supplied_next: Option<EqCursor> = d.get()?;
    d.finish()?;
    if supplied_next != next {
        return Err(ProofError::InvalidProof);
    }
    Ok(VerifiedEq::Page(VerifiedPage {
        rows,
        next: next.map(VerifiedContinuation),
        posting_count: count,
    }))
}

// Generation keeps internal maps private. Snapshot supplies an immutable
// catalog and its loaders; no host can mutate or inspect those maps.
struct Serving<'a> {
    caps: ProofLimits,
    meter: Meter<'a>,
    bytes: usize,
    nodes: usize,
}
impl<'a> Serving<'a> {
    /// Start a response and account its fixed envelope.
    fn new(caps: ProofLimits, header: &'a StateHeader, budget: Budget) -> Result<Self, ProofError> {
        let mut serving = Serving {
            caps,
            meter: Meter::new(&header.pricing, budget, None),
            bytes: 0,
            nodes: 0,
        };
        // Version, response kind, snapshot, query digest and header are
        // bounded independently of state.
        serving.append(4 + 1 + SnapshotRef::MIN_ENCODED_LEN + 32 + StateHeader::MIN_ENCODED_LEN)?;
        Ok(serving)
    }
    /// Look a namespace up and prove its catalog path.
    fn namespace(
        &mut self,
        catalog: &Catalog,
        nodes: &Nodes,
        id: NamespaceId,
    ) -> Result<(Option<NamespaceState>, Vec<Vec<u8>>), ProofError> {
        self.meter.charge(Op::DirectoryLookup, 1)?;
        let loader = nodes.catalog();
        let namespace = catalog
            .get(&id, &loader, &mut Probe::new())
            .map_err(|_| ProofError::StorageUnavailable)?;
        let path = self.path(catalog, &id, &loader, META_NODE_BYTES)?;
        Ok((namespace, path))
    }
    /// Charge the probe for row `id` and load it. Returns the row with the
    /// bytes a read of it is charged for.
    fn probe_row(
        &mut self,
        namespace: &NamespaceState,
        loaders: &NamespaceLoaders<'_>,
        id: &RecordId,
        limits: Limits,
    ) -> Result<(StoredRecord, usize), ProofError> {
        self.meter.charge(Op::RecordProbe, 1)?;
        let row: StoredRecord = namespace
            .typed
            .rows
            .get(id, &loaders.rows, &mut Probe::new())
            .map_err(|_| ProofError::StorageUnavailable)?
            .ok_or(ProofError::InvalidProof)?;
        if row.cells.len() > limits.max_cells.min(64)
            || row
                .cells
                .iter()
                .any(|(_, cell)| cell.value.encoded_len() > limits.max_payload_len().max(32))
        {
            return Err(ProofError::ProofLimitExceeded);
        }
        let read_bytes = row.key.as_bytes().len()
            + row
                .cells
                .iter()
                .map(|(name, cell)| name.len() + cell.value.encoded_len())
                .sum::<usize>();
        Ok((row, read_bytes))
    }
    /// Charge a probed row as a result and write its id, row path and key
    /// path.
    fn emit_row(
        &mut self,
        e: &mut Encoder,
        namespace: &NamespaceState,
        loaders: &NamespaceLoaders<'_>,
        id: &RecordId,
        row: &StoredRecord,
        read_bytes: usize,
    ) -> Result<(), ProofError> {
        self.meter
            .charge_group(&[(Op::ResultRow, 1), (Op::ReadByte, read_bytes as u64)])?;
        self.append(8)?;
        e.put(id);
        // Canonical row: key length + key + cell count; each cell has
        // name length/name, kind, tag, and at most four length bytes.
        // A present id's proof terminates at exactly this row. Other
        // path nodes are branches/extensions, bounded by 1024 bytes.
        let row_bound = read_bytes
            .checked_add(128)
            .and_then(|n| n.checked_add(row.cells.len().checked_mul(10)?))
            .ok_or(ProofError::ProofLimitExceeded)?
            .max(META_NODE_BYTES);
        let row_path = self.path(&namespace.typed.rows, id, &loaders.rows, row_bound)?;
        write_path(e, &row_path);
        let key_path = self.path(
            &namespace.typed.keys,
            &row.key,
            &loaders.keys,
            META_NODE_BYTES,
        )?;
        write_path(e, &key_path);
        Ok(())
    }
    /// Close a response whose encoding must be exactly the bytes accounted.
    fn finish(self, bytes: Vec<u8>, posting_count: usize) -> Result<GeneratedProof, ProofError> {
        if bytes.len() != self.bytes {
            return Err(ProofError::InvalidProof);
        }
        let (mut receipt, _) = self.meter.finish(ReceiptKind::Read, Outcome::Applied);
        receipt.model_version = PROOF_READ_MODEL;
        Ok(GeneratedProof {
            bytes,
            receipt,
            posting_count,
            supplied_nodes: self.nodes,
        })
    }
    fn append_capacity(&self, bytes: usize) -> Result<(), ProofError> {
        if self
            .bytes
            .checked_add(bytes)
            .is_none_or(|n| n > self.caps.max_proof_bytes)
        {
            return Err(ProofError::ProofLimitExceeded);
        }
        self.meter
            .check_capacity(&[(Op::ProofByte, bytes as u64)])?;
        Ok(())
    }
    fn append(&mut self, bytes: usize) -> Result<(), ProofError> {
        self.append_capacity(bytes)?;
        self.meter.charge(Op::ProofByte, bytes as u64)?;
        self.bytes += bytes;
        Ok(())
    }
    fn path<K: TrieKey, V: TrieValue + Send + Sync + 'static>(
        &mut self,
        map: &MerkleMap<K, V>,
        key: &K,
        loader: &Loader<'_>,
        max_node: usize,
    ) -> Result<Vec<Vec<u8>>, ProofError> {
        self.path_bounded(map, key, loader, max_node, K::MAX_LEN)
    }
    /// [`Self::path`] for a map whose keys this instance bounds below
    /// `K::MAX_LEN` (term keys under the instance's limits): a path for a
    /// key of at most `max_key_len` bytes visits at most `2 · max_key_len + 1`
    /// nodes, and the value object of a value held by hash.
    fn path_bounded<K: TrieKey, V: TrieValue + Send + Sync + 'static>(
        &mut self,
        map: &MerkleMap<K, V>,
        key: &K,
        loader: &Loader<'_>,
        max_node: usize,
        max_key_len: usize,
    ) -> Result<Vec<Vec<u8>>, ProofError> {
        // The path, and the value object of a value held by hash.
        let structural = 2 * max_key_len + 2;
        self.append(4)?;
        if map.is_empty() {
            return Ok(Vec::new());
        }
        let mut path = Vec::new();
        let mut iter = map.proof(key, loader);
        loop {
            self.append_capacity(max_node + 4)?;
            self.meter.check_capacity(&[
                (Op::ProofNode, structural as u64),
                (Op::ProofByte, (max_node + 4) as u64),
            ])?;
            if self.nodes >= self.caps.max_nodes {
                return Err(ProofError::ProofLimitExceeded);
            }
            let before = iter.probe().nodes;
            let next = iter.next();
            let visited = iter.probe().nodes - before;
            self.meter.charge(Op::ProofNode, visited)?;
            if iter.probe().nodes > structural as u64 {
                return Err(ProofError::InvalidProof);
            }
            let Some(node) = next else {
                break;
            };
            let node = node.map_err(|_| ProofError::StorageUnavailable)?;
            if node.len() > max_node {
                return Err(ProofError::ProofLimitExceeded);
            }
            self.append(node.len() + 4)?;
            self.nodes += 1;
            path.push(node);
        }
        Ok(path)
    }
}
fn write_path(e: &mut Encoder, path: &[Vec<u8>]) {
    e.length(path.len());
    for node in path {
        e.bytes(node);
    }
}

pub(crate) fn generate(
    catalog: &Catalog,
    nodes: &Nodes,
    header: StateHeader,
    limits: Limits,
    request: &EqRequest,
    caps: ProofLimits,
    budget: Budget,
) -> Result<GeneratedProof, ProofError> {
    validate_request(request, caps, limits)?;
    if header.root() != request.snapshot.state_root {
        return Err(ProofError::InvalidRequest);
    }
    let mut serving = Serving::new(caps, &header, budget)?;
    let (namespace, catalog_path) = serving.namespace(catalog, nodes, request.query.namespace)?;
    let mut e = Encoder::new();
    e.u32(PROOF_VERSION);
    e.put(&request.snapshot);
    e.put(&request.query.digest());
    let mut posting_count = 0;
    if let Some(namespace) = namespace {
        if namespace.descriptor.id != request.query.namespace {
            return Err(ProofError::InvalidProof);
        }
        e.u8(2);
        e.put(&header);
        write_path(&mut e, &catalog_path);
        let loaders = nodes.namespace(request.query.namespace);
        serving
            .meter
            .charge_group(&[(Op::QueryGroup, 1), (Op::TermSeek, 1)])?;
        let term_key = TermKey::value(&request.query.attribute, &request.query.value);
        let posting = namespace
            .typed
            .terms
            .get(&term_key, &loaders.terms, &mut Probe::new())
            .map_err(|_| ProofError::StorageUnavailable)?;
        if posting
            .as_ref()
            .is_some_and(|p| p.0.len() > caps.max_posting_ids as u64)
        {
            return Err(ProofError::ProofLimitExceeded);
        }
        let term_path = serving.path_bounded(
            &namespace.typed.terms,
            &term_key,
            &loaders.terms,
            META_NODE_BYTES,
            TermKey::max_len_for(&limits),
        )?;
        write_path(&mut e, &term_path);
        serving.append(4)?;
        let mut ids = Vec::new();
        if let Some(posting) = posting {
            posting_count =
                usize::try_from(posting.0.len()).map_err(|_| ProofError::ProofLimitExceeded)?;
            let mut iter = posting.0.iter(&loaders.postings);
            for _ in 0..posting_count {
                serving.append(8)?;
                serving.meter.charge(Op::PostingEntry, 1)?;
                let (id, Member) = iter
                    .next()
                    .ok_or(ProofError::InvalidProof)?
                    .map_err(|_| ProofError::StorageUnavailable)?;
                ids.push(id);
            }
        }
        e.put(&ids);
        let (selected, next) = page_slice(&ids, request)?;
        serving.append(4)?;
        e.length(selected.len());
        let row_bound = row_node_bound(limits)?;
        for id in selected {
            // The configured maximum is an allocation guard, not the size of
            // this row. Large payload limits must not reject tiny witnesses.
            if row_bound > caps.max_allocated_bytes {
                return Err(ProofError::ProofLimitExceeded);
            }
            serving
                .meter
                .check_capacity(&[(Op::RecordProbe, 1), (Op::ResultRow, 1)])?;
            let (row, read_bytes) = serving.probe_row(&namespace, &loaders, id, limits)?;
            serving.emit_row(&mut e, &namespace, &loaders, id, &row, read_bytes)?;
        }
        serving.append(
            1 + if next.is_some() {
                EqCursor::MIN_ENCODED_LEN
            } else {
                0
            },
        )?;
        e.put(&next);
    } else {
        if request.continuation.is_some() {
            return Err(ProofError::CursorMismatch);
        }
        e.u8(1);
        e.put(&header);
        write_path(&mut e, &catalog_path);
    }
    serving.finish(e.into_bytes(), posting_count)
}

/// Fixed 32-byte host-key paths are at most 65 nodes. Bound untrusted evidence
/// before allocating or invoking the trie walker.
pub const HOST_PROOF_CAP: usize = 128 * 1024;
pub fn verify_host(
    root: B256,
    key: &[u8; 32],
    bytes: &[u8],
) -> Result<Option<Vec<u8>>, ProofError> {
    if bytes.len() > HOST_PROOF_CAP {
        return Err(ProofError::ProofLimitExceeded);
    }
    let mut d = Decoder::new(bytes);
    if d.u32()? != 1 {
        return Err(ProofError::InvalidProof);
    }
    let header: StateHeader = d.get()?;
    if header.root() != root {
        return Err(ProofError::InvalidProof);
    }
    // At most 2·32 + 1 nodes and a value object.
    let count = bounded_count(&mut d, 66, 4)?;
    let mut path = Vec::with_capacity(count);
    for _ in 0..count {
        let node = d.bytes()?;
        if node.len() > (crate::HOST_VALUE_MAX + 1024).max(arkiv_db_trie::max_node_len(32)) {
            return Err(ProofError::ProofLimitExceeded);
        }
        path.push(node);
    }
    if d.remaining() != 0 {
        return Err(ProofError::InvalidProof);
    }
    walk(header.host_root, key, &path)
        .map_err(|_| ProofError::InvalidProof)?
        .map(|bytes| {
            let blob = crate::layout::Blob::decode(&bytes).map_err(|_| ProofError::InvalidProof)?;
            if blob.0.len() > crate::HOST_VALUE_MAX {
                return Err(ProofError::InvalidProof);
            }
            Ok(blob.0.to_vec())
        })
        .transpose()
}
