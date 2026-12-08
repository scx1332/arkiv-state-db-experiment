//! A durable catalog of proposer-authenticated native headers and Eq proofs,
//! in an append-only log (`headers/`,
//! docs/proposals/2026-12-08-append-only-history.md). This follower never
//! executes transaction bodies and makes no finality claim.
//!
//! Each poll that changes the catalog is one record: the headers it
//! accepts, the certificates it saw first at heights without one, the new
//! head and the highest height observed, and on equivocation the evidence.

use super::{
    ErrorCode, Result,
    appendlog::{AppendLog, Limits, LogStats, Media, RowKind, RowUpdate},
    protocol::{SignedGenesis, SignedHeader},
};
use crate::health::Health;
use arkiv_db::proof::{EqRequest, VerifiedContinuation, VerifiedEq, verify_eq};
use arkiv_db::{Decode, decode_exact, encode};
use std::{collections::BTreeMap, sync::Arc};

pub const PROFILE: [u8; 16] = *b"signed-headers\0\0";
const CERTIFICATE_LEN: usize = 4 + 32 + 156 + 65;
const GENESIS_CAP: usize = 64 * 1024;
pub const HEADER_BATCH: usize = 64;
/// Record kinds: a poll, and a poll that ends with equivocation evidence.
pub const CATALOG: u8 = 1;
pub const CATALOG_CONFLICT: u8 = 2;
/// observed height ‖ accepted count ‖ observation count, then the head
/// header when no header is accepted (else the head is the last accepted
/// one), the accepted certificates, the observed ones.
const CATALOG_PREFIX: usize = 8 + 2 + 2;
const HEADER_LEN: usize = crate::Header::MIN_ENCODED_LEN;
/// Where a certificate's native header and its height are in its encoding.
const CERTIFICATE_HEADER: usize = 4 + 32;
const CERTIFICATE_HEIGHT: usize = CERTIFICATE_HEADER + 4 + 8;

/// Where a catalog record's certificates start.
fn certificates_at(accepted: usize) -> usize {
    CATALOG_PREFIX + if accepted == 0 { HEADER_LEN } else { 0 }
}

/// A catalog record, decoded only as far as its layout.
pub(crate) struct Catalog<'a> {
    pub head: &'a [u8],
    pub observed: u64,
    pub accepted: Vec<&'a [u8]>,
    pub observations: Vec<&'a [u8]>,
    pub conflict: Option<&'a [u8]>,
}

pub(crate) fn split_catalog(kind: u8, payload: &[u8]) -> Option<Catalog<'_>> {
    let observed = u64::from_be_bytes(payload.get(..8)?.try_into().ok()?);
    let accepted = usize::from(u16::from_be_bytes(payload.get(8..10)?.try_into().ok()?));
    let observations = usize::from(u16::from_be_bytes(payload.get(10..12)?.try_into().ok()?));
    let certificates = payload.get(certificates_at(accepted)..)?;
    let listed = (accepted + observations) * CERTIFICATE_LEN;
    let conflict = match kind {
        CATALOG if certificates.len() == listed => None,
        CATALOG_CONFLICT if certificates.len() == listed + 2 * CERTIFICATE_LEN => {
            Some(&certificates[listed..])
        }
        _ => return None,
    };
    let mut chunks = certificates[..listed].chunks_exact(CERTIFICATE_LEN);
    let accepted: Vec<&[u8]> = chunks.by_ref().take(accepted).collect();
    let head = match accepted.last() {
        Some(last) => &last[CERTIFICATE_HEADER..CERTIFICATE_HEADER + HEADER_LEN],
        None => &payload[CATALOG_PREFIX..CATALOG_PREFIX + HEADER_LEN],
    };
    Some(Catalog {
        head,
        observed,
        accepted,
        observations: chunks.collect(),
        conflict,
    })
}

fn certificate_height(bytes: &[u8]) -> Option<u64> {
    Some(u64::from_be_bytes(
        bytes
            .get(CERTIFICATE_HEIGHT..CERTIFICATE_HEIGHT + 8)?
            .try_into()
            .ok()?,
    ))
}

/// Accepted headers are block rows; first observations, observation rows.
pub(crate) fn rows(kind: u8, payload: &[u8]) -> Option<Vec<RowUpdate>> {
    let catalog = split_catalog(kind, payload)?;
    let start = certificates_at(catalog.accepted.len());
    let mut rows = Vec::with_capacity(catalog.accepted.len() + catalog.observations.len());
    for (index, (certificate, kind)) in catalog
        .accepted
        .iter()
        .map(|c| (c, RowKind::Block))
        .chain(
            catalog
                .observations
                .iter()
                .map(|c| (c, RowKind::Observation)),
        )
        .enumerate()
    {
        rows.push(RowUpdate {
            height: certificate_height(certificate)?,
            start: (start + index * CERTIFICATE_LEN) as u32,
            len: CERTIFICATE_LEN as u32,
            kind,
        });
    }
    Some(rows)
}

pub struct Light {
    log: AppendLog,
    pub genesis: SignedGenesis,
    pub head: crate::Header,
    pub health: Health,
    pub observed: u64,
}

impl Light {
    pub fn create(
        media: Arc<dyn Media>,
        genesis: SignedGenesis,
        certificate: SignedHeader,
    ) -> Result<Self> {
        genesis.spec()?;
        authenticate(&genesis, &certificate)?;
        if certificate.header != genesis.header() {
            return Err(ErrorCode::IdentityMismatch.into());
        }
        if encode(&genesis).len() > GENESIS_CAP {
            return Err(ErrorCode::CapacityReached.into());
        }
        let log = AppendLog::create(media, PROFILE, genesis.hash(), rows, Limits::default())?;
        let head = certificate.header;
        let mut light = Self {
            log,
            genesis,
            head,
            health: Health::Following,
            observed: 0,
        };
        light.commit_catalog(head, 0, &[certificate], &[], None)?;
        Ok(light)
    }

    pub fn open(media: Arc<dyn Media>, expected: &SignedGenesis) -> Result<Self> {
        expected.spec()?;
        if !AppendLog::exists(media.as_ref())? {
            return Err(ErrorCode::IdentityMismatch.caused_by("no header store"));
        }
        let log = AppendLog::open(media, PROFILE, expected.hash(), rows, Limits::default())?;
        let corrupt = |e: crate::signed::Error| ErrorCode::StorageCorrupt.caused_by(e.diagnostic());
        if let Some(located) = log.latest(CATALOG_CONFLICT) {
            let payload = log.read_record(&located)?;
            let evidence = split_catalog(CATALOG_CONFLICT, &payload)
                .and_then(|catalog| catalog.conflict)
                .ok_or(ErrorCode::StorageCorrupt)?;
            let (first, second): (SignedHeader, SignedHeader) =
                decode_exact(evidence).map_err(|e| ErrorCode::StorageCorrupt.caused_by(e))?;
            authenticate(expected, &first).map_err(corrupt)?;
            authenticate(expected, &second).map_err(corrupt)?;
            if first.header.height != second.header.height
                || first.header.hash() == second.header.hash()
            {
                return Err(ErrorCode::StorageCorrupt.into());
            }
            return Err(ErrorCode::ChainConflict.into());
        }
        let located = log.latest(CATALOG).ok_or(ErrorCode::StorageCorrupt)?;
        let payload = log.read_record(&located)?;
        let catalog = split_catalog(CATALOG, &payload).ok_or(ErrorCode::StorageCorrupt)?;
        let head: crate::Header =
            decode_exact(catalog.head).map_err(|e| ErrorCode::StorageCorrupt.caused_by(e))?;
        let observed = catalog.observed;
        if observed < head.height {
            return Err(ErrorCode::StorageCorrupt.into());
        }
        let mut light = Self {
            log,
            head: expected.header(),
            genesis: expected.clone(),
            health: Health::Following,
            observed,
        };
        let certificate = light.read_header(head.height)?;
        if certificate.header != head {
            return Err(ErrorCode::StorageCorrupt.into());
        }
        // Bounded continuity validation: the accepted head and its immediate
        // predecessor, plus the genesis certificate. No historical scan.
        if light.read_header(0)?.header != light.genesis.header() {
            return Err(ErrorCode::StorageCorrupt.into());
        }
        if head.height > 0 {
            let parent = light.read_header(head.height - 1)?;
            crate::validate::check_header(
                &light.genesis.spec()?,
                &parent.header,
                &certificate.header,
            )
            .map_err(|_| ErrorCode::StorageCorrupt)?;
        }
        light.head = certificate.header;
        Ok(light)
    }

    fn available(&self) -> Result<()> {
        match self.health {
            Health::ChainConflict => Err(ErrorCode::ChainConflict.into()),
            Health::StorageFenced => Err(ErrorCode::CommitUncertain.into()),
            _ => Ok(()),
        }
    }

    /// The certificate a row of `height` names, authenticated.
    fn row_certificate(&self, height: u64, kind: Option<RowKind>) -> Result<Option<SignedHeader>> {
        let Some(row) = self.log.row(height)? else {
            return Ok(None);
        };
        if kind.is_some_and(|kind| kind != row.kind) {
            return Ok(None);
        }
        let bytes = self.log.read_row(&row, CERTIFICATE_LEN)?;
        let certificate: SignedHeader =
            decode_exact(&bytes).map_err(|e| ErrorCode::StorageCorrupt.caused_by(e))?;
        authenticate(&self.genesis, &certificate)
            .map_err(|e| ErrorCode::StorageCorrupt.caused_by(e.diagnostic()))?;
        if certificate.header.height != height {
            return Err(ErrorCode::StorageCorrupt.into());
        }
        Ok(Some(certificate))
    }

    fn read_header(&self, height: u64) -> Result<SignedHeader> {
        self.row_certificate(height, Some(RowKind::Block))?
            .ok_or_else(|| ErrorCode::StorageCorrupt.caused_by(format_args!("header {height}")))
    }

    /// The accepted header of `height`, or the first certificate seen there.
    fn read_observation(&self, height: u64) -> Result<Option<SignedHeader>> {
        self.row_certificate(height, None)
    }

    pub fn header(&self, height: u64) -> Result<SignedHeader> {
        self.available()?;
        if height > self.head.height {
            return Err(ErrorCode::BlockNotSynced.into());
        }
        self.read_header(height)
    }

    fn freeze(&mut self, first: &SignedHeader, second: &SignedHeader) -> Result<()> {
        // Defense in depth: no caller can write a conflict marker from an
        // unauthenticated header, including one found in persistent storage.
        authenticate(&self.genesis, first)?;
        authenticate(&self.genesis, second)?;
        if first.header.height != second.header.height
            || first.header.hash() == second.header.hash()
        {
            return Err(ErrorCode::InvalidRequest.into());
        }
        self.health = Health::ChainConflict;
        self.commit_catalog(
            self.head,
            self.observed.max(first.header.height),
            &[],
            &[],
            Some(encode(&(first.clone(), second.clone()))),
        )?;
        Err(ErrorCode::ChainConflict.into())
    }

    pub fn append(&mut self, headers: &[SignedHeader], sampled: &SignedHeader) -> Result<()> {
        self.available()?;
        if headers.len() > HEADER_BATCH {
            return Err(ErrorCode::InvalidRequest.into());
        }
        authenticate(&self.genesis, sampled)?;
        for certificate in headers {
            authenticate(&self.genesis, certificate)?;
        }
        let mut observations: BTreeMap<u64, SignedHeader> = BTreeMap::new();
        let mut observed = self.observed;
        for certificate in headers.iter().chain(std::iter::once(sampled)) {
            let height = certificate.header.height;
            observed = observed.max(height);
            let prior = if let Some(prior) = observations.get(&height) {
                Some(prior.clone())
            } else {
                self.read_observation(height)?
            };
            if let Some(prior) = prior {
                if prior.header.hash() != certificate.header.hash() {
                    return self.freeze(&prior, certificate);
                }
            } else {
                observations.insert(height, certificate.clone());
            }
        }
        let result = self.validate_append(headers, sampled);
        let (current, accepted) = match result {
            Ok(value) => value,
            Err(error) => {
                // An authentic certificate remains evidence even when its
                // batch cannot extend our chain. Preserve it without accepting
                // that header as a proof root.
                if !observations.is_empty() {
                    let observations: Vec<_> = observations.into_values().collect();
                    self.commit_catalog(self.head, observed, &[], &observations, None)?;
                }
                return Err(error);
            }
        };
        // An accepted header is the first one seen at its height.
        for certificate in &accepted {
            observations.remove(&certificate.header.height);
        }
        let observations: Vec<_> = observations.into_values().collect();
        if !accepted.is_empty() || !observations.is_empty() {
            self.commit_catalog(current, observed, &accepted, &observations, None)?;
        }
        self.health = if self.head.height == sampled.header.height {
            Health::Following
        } else {
            Health::Stalled
        };
        Ok(())
    }

    fn validate_append(
        &self,
        headers: &[SignedHeader],
        sampled: &SignedHeader,
    ) -> Result<(crate::Header, Vec<SignedHeader>)> {
        let mut current = self.head;
        let mut accepted: Vec<SignedHeader> = Vec::new();
        let spec = self.genesis.spec()?;
        for certificate in headers {
            let h = &certificate.header;
            if h.height <= self.head.height {
                let known = self.read_header(h.height)?;
                if known.header.hash() != h.hash() {
                    return Err(ErrorCode::StorageCorrupt.into());
                }
                continue;
            }
            if let Some(known) = accepted
                .iter()
                .find(|known| known.header.height == h.height)
            {
                if known.header.hash() != h.hash() {
                    return Err(ErrorCode::StorageCorrupt.into());
                }
                continue;
            }
            if current.height.checked_add(1) != Some(h.height) {
                return Err(ErrorCode::BlockNotSynced.into());
            }
            crate::validate::check_header(&spec, &current, h)
                .map_err(|_| ErrorCode::InvalidHeader)?;
            self.genesis.check_successor_timestamp(&current, h)?;
            current = *h;
            accepted.push(certificate.clone());
        }
        if let Some(known) = accepted
            .iter()
            .find(|known| known.header.height == sampled.header.height)
            && known.header.hash() != sampled.header.hash()
        {
            return Err(ErrorCode::StorageCorrupt.into());
        }
        if current.height > sampled.header.height {
            if accepted.is_empty() {
                return Ok((self.head, accepted));
            }
            return Err(ErrorCode::BlockNotSynced.into());
        }
        Ok((current, accepted))
    }

    fn commit_catalog(
        &mut self,
        head: crate::Header,
        observed: u64,
        accepted: &[SignedHeader],
        observations: &[SignedHeader],
        conflict: Option<Vec<u8>>,
    ) -> Result<()> {
        let mut payload = observed.to_be_bytes().to_vec();
        payload.extend_from_slice(&(accepted.len() as u16).to_be_bytes());
        payload.extend_from_slice(&(observations.len() as u16).to_be_bytes());
        // The head is stored once: as the last accepted header, if any.
        match accepted.last() {
            Some(last) if last.header != head => return Err(ErrorCode::InvalidRequest.into()),
            Some(_) => {}
            None => payload.extend_from_slice(&encode(&head)),
        }
        for certificate in accepted.iter().chain(observations) {
            payload.extend_from_slice(&encode(certificate));
        }
        let kind = match &conflict {
            Some(evidence) => {
                payload.extend_from_slice(evidence);
                CATALOG_CONFLICT
            }
            None => CATALOG,
        };
        match self.log.append(kind, &payload, true) {
            Ok(_) => {
                self.head = head;
                self.observed = observed;
                Ok(())
            }
            Err(error) => {
                self.health = Health::StorageFenced;
                Err(error)
            }
        }
    }

    /// Ends this handle with a checkpoint: the next open reads nothing again.
    pub fn close(self) -> Result<()> {
        self.log.close()
    }

    /// A checkpoint, as at [`Self::close`], for a process that exits
    /// without dropping this handle.
    pub fn checkpoint(&mut self) -> Result<()> {
        if self.log.fenced() {
            return Ok(());
        }
        self.log.checkpoint()
    }

    pub fn stats(&self) -> Arc<LogStats> {
        self.log.stats()
    }

    /// Verifies the unchanged native Eq format against an accepted certificate.
    pub fn verify(
        &self,
        request: &EqRequest,
        previous: Option<&VerifiedContinuation>,
        bytes: &[u8],
    ) -> Result<VerifiedEq> {
        let h = self.header(request.snapshot.height)?.header;
        verify_eq_at(&self.genesis, &h, request, previous, bytes)
    }

    /// Complete range evidence anchored in an accepted producer certificate.
    pub fn verify_range(
        &self,
        request: &arkiv_db::proof::RangeRequest,
        bytes: &[u8],
    ) -> Result<arkiv_db::proof::VerifiedRange> {
        let h = self.header(request.snapshot.height)?.header;
        verify_range_at(&self.genesis, &h, request, bytes)
    }
}

/// [`Light::verify`] against `h`, the header of a certificate the catalog
/// accepted, read before: the node verifies after releasing its lock and
/// then confirms the catalog still holds `h`.
pub fn verify_eq_at(
    genesis: &SignedGenesis,
    h: &crate::Header,
    request: &EqRequest,
    previous: Option<&VerifiedContinuation>,
    bytes: &[u8],
) -> Result<VerifiedEq> {
    if request.snapshot.genesis_hash != genesis.hash()
        || request.snapshot.block_hash != h.hash()
        || request.snapshot.state_root != h.state_root
    {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let verified = verify_eq(
        request,
        previous,
        bytes,
        crate::simulator::wire::proof_limits(),
        genesis.genesis.limits,
    )?;
    if request.query.namespace.ordinal() == 1
        && let VerifiedEq::Page(page) = &verified
    {
        for row in &page.rows {
            crate::arkiv::validate_proven_row(row).map_err(|_| ErrorCode::InvalidProof)?;
            let entity = crate::arkiv::project(row).map_err(|_| ErrorCode::InvalidProof)?;
            if entity.created_at > h.height
                || entity.updated_at > h.height
                || (entity.expires_at != u64::MAX && entity.expires_at <= h.height)
            {
                return Err(ErrorCode::InvalidProof.into());
            }
        }
    }
    Ok(verified)
}

/// [`Light::verify_range`] against `h`, as [`verify_eq_at`].
pub fn verify_range_at(
    genesis: &SignedGenesis,
    h: &crate::Header,
    request: &arkiv_db::proof::RangeRequest,
    bytes: &[u8],
) -> Result<arkiv_db::proof::VerifiedRange> {
    if request.snapshot.genesis_hash != genesis.hash()
        || request.snapshot.block_hash != h.hash()
        || request.snapshot.state_root != h.state_root
    {
        return Err(ErrorCode::InvalidRequest.into());
    }
    let verified = arkiv_db::proof::verify_range(
        request,
        bytes,
        crate::simulator::wire::range_proof_limits()?,
        genesis.genesis.limits,
    )?;
    if request.query.namespace.ordinal() == 1
        && let arkiv_db::proof::VerifiedRange::Complete(result) = &verified
    {
        for row in &result.rows {
            crate::arkiv::validate_proven_row(row).map_err(|_| ErrorCode::InvalidProof)?;
            let entity = crate::arkiv::project(row).map_err(|_| ErrorCode::InvalidProof)?;
            if entity.created_at > h.height
                || entity.updated_at > h.height
                || (entity.expires_at != u64::MAX && entity.expires_at <= h.height)
            {
                return Err(ErrorCode::InvalidProof.into());
            }
        }
    }
    Ok(verified)
}

fn authenticate(genesis: &SignedGenesis, certificate: &SignedHeader) -> Result<()> {
    certificate.authenticate(genesis)?;
    let h = certificate.header;
    if h.chain_id != genesis.genesis.chain_id
        || h.timestamp_ms < genesis.earliest_timestamp(h.height)?
    {
        return Err(ErrorCode::InvalidHeader.into());
    }
    Ok(())
}

/// Verify account and burn-counter membership against an already accepted
/// header. The genesis hash authenticates allocation defaults for absent keys.
pub fn verify_account(
    genesis: &SignedGenesis,
    header: &crate::Header,
    actor: arkiv_db::OwnerId,
    account_proof: &[u8],
    supply_proof: &[u8],
) -> Result<(
    crate::accounts::Account,
    alloy_primitives::U256,
    alloy_primitives::U256,
)> {
    let config = &genesis.accounts;
    let root = header.state_root;
    let account = config.resolve(
        actor,
        arkiv_db::proof::verify_host(root, &crate::accounts::account_key(actor), account_proof)?,
    )?;
    let burned = crate::accounts::burned(arkiv_db::proof::verify_host(
        root,
        &crate::accounts::BURN_KEY,
        supply_proof,
    )?)?;
    let initial = config
        .initial_supply()
        .map_err(|_| ErrorCode::InvalidProof)?;
    if burned > initial || account.balance > initial - burned {
        return Err(ErrorCode::InvalidProof.into());
    }
    Ok((account, burned, initial))
}
