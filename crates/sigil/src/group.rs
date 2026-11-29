//! A Sigil group over openmls (spec §4).
//!
//! [`Device`] is one installation: its MLS signature key and credential.
//! [`Group`] is one MLS group seen from one device, plus what Sigil keeps
//! alongside: the services table and policy (both GroupContext extensions),
//! the state key of every epoch this device has been in, and who held each
//! leaf in each epoch, so a stored record's signature can be checked after
//! the epoch is gone.
//!
//! # A commit's life
//!
//! ```text
//! committer: add / remove / change_policy ──▶ Commit { commit, welcome }
//!            server accepts it (first commit for the epoch wins)
//!            confirm()  ──▶ link records to store       (or discard() if refused)
//! members:   process(commit) ──▶ policy checked ──▶ merged, or refused
//! newcomer:  join(welcome)
//! ```
//!
//! A commit the policy doesn't allow is refused by every member, so the
//! epoch it would start never forms. The server can't add anyone: it has no
//! signature key in the group, and members verify every credential.

use std::collections::{BTreeMap, HashMap};

use openmls::prelude::tls_codec::{Deserialize as _, Serialize as _};
use openmls::prelude::*;
use openmls_basic_credential::SignatureKeyPair;
use openmls_rust_crypto::OpenMlsRustCrypto;

use crate::keys::{self, Exporter, StateKey};
use crate::policy::{Change, History, Policy, Proposal as Change1};
use crate::record::{self, Header, RecordKind};
use crate::service::{Kind, ServiceId, Services};
use crate::{Error, GroupId, Result, UserId};

pub const CIPHERSUITE: Ciphersuite = Ciphersuite::MLS_128_DHKEMX25519_AES128GCM_SHA256_Ed25519;
/// GroupContext extension carrying the [`Services`] table.
pub const EXT_SERVICES: u16 = 0xF5A1;
/// GroupContext extension carrying the [`Policy`].
pub const EXT_POLICY: u16 = 0xF5A2;

/// Handshake messages go in the clear, so the server sees the roster and
/// policy it enforces; application messages are always encrypted.
const WIRE: WireFormatPolicy = MIXED_PLAINTEXT_WIRE_FORMAT_POLICY;

fn mls<E: std::fmt::Debug>(e: E) -> Error {
    Error::Mls(format!("{e:?}"))
}

/// Turns a credential into the person it names, or refuses it. In
/// production this checks an identity-service certificate (spec §4.2).
pub trait Credentials {
    fn verify(&self, credential: &Credential, signature_key: &[u8]) -> Result<UserId>;
}

/// Takes a basic credential's identity at its word. For tests and local
/// development only: anyone can claim any name with it.
pub struct Unverified;

impl Credentials for Unverified {
    fn verify(&self, credential: &Credential, _: &[u8]) -> Result<UserId> {
        let basic = BasicCredential::try_from(credential.clone()).map_err(|e| Error::Credential(format!("{e:?}")))?;
        String::from_utf8(basic.identity().to_vec()).map_err(|_| Error::Credential("identity is not text".into()))
    }
}

fn capabilities() -> Capabilities {
    Capabilities::builder()
        .extensions(vec![ExtensionType::Unknown(EXT_SERVICES), ExtensionType::Unknown(EXT_POLICY)])
        .build()
}

/// One installation: its MLS state, signature key and credential.
pub struct Device {
    provider: OpenMlsRustCrypto,
    signer: SignatureKeyPair,
    credential: CredentialWithKey,
    user: UserId,
}

impl Device {
    /// A device for `user`, with a fresh signature key.
    ///
    /// Its credential is a basic one naming `user`; replacing it with an
    /// identity-service certificate is the identity spec's work.
    pub fn new(user: &str) -> Result<Device> {
        let provider = OpenMlsRustCrypto::default();
        let signer = SignatureKeyPair::new(CIPHERSUITE.signature_algorithm()).map_err(mls)?;
        signer.store(provider.storage()).map_err(mls)?;
        let credential = CredentialWithKey {
            credential: BasicCredential::new(user.as_bytes().to_vec()).into(),
            signature_key: signer.to_public_vec().into(),
        };
        Ok(Device { provider, signer, credential, user: user.to_string() })
    }

    pub fn user(&self) -> &str {
        &self.user
    }

    /// The device's signature public key: how servers name it.
    pub fn public_key(&self) -> Vec<u8> {
        self.signer.to_public_vec()
    }

    /// Sign `payload` with the device key, labelled so the signature can't
    /// be mistaken for one over a record, action or MLS structure.
    pub fn sign(&self, label: &str, payload: &[u8]) -> Result<Vec<u8>> {
        use openmls_traits::signatures::Signer as _;
        self.signer.sign(&[label.as_bytes(), b"\0", payload].concat()).map_err(mls)
    }

    /// The device's credential with its key, serialized: the issuer of an
    /// [`action`](crate::action).
    pub fn issuer(&self) -> Result<crate::action::Issuer> {
        Ok(crate::action::Issuer {
            credential: self.credential.credential.tls_serialize_detached().map_err(mls)?,
            signature_key: self.public_key(),
        })
    }

    /// The device's signer, for [`action::Action::sign`](crate::action::Action::sign).
    pub fn signer(&self) -> &SignatureKeyPair {
        &self.signer
    }

    /// A fresh KeyPackage, for the server to hand to whoever adds this
    /// device. Each is good for one add.
    pub fn key_package(&self) -> Result<Vec<u8>> {
        let bundle = KeyPackage::builder()
            .leaf_node_capabilities(capabilities())
            .build(CIPHERSUITE, &self.provider, &self.signer, self.credential.clone())
            .map_err(mls)?;
        bundle.key_package().tls_serialize_detached().map_err(mls)
    }
}

/// An outgoing commit: send `commit` to the server, and `welcome` to the
/// newcomers once the server has accepted it.
#[derive(Debug)]
pub struct Commit {
    pub commit: Vec<u8>,
    pub welcome: Option<Vec<u8>>,
}

/// What an incoming message turned out to be.
#[derive(Debug, PartialEq, Eq)]
pub enum Incoming {
    /// The group moved to a new epoch.
    Epoch(u64),
    /// This device was removed. The group is no longer usable.
    Removed,
    /// A reliable realtime message.
    Message { service: ServiceId, sender: UserId, bytes: Vec<u8> },
}

/// An opened record.
#[derive(Debug, PartialEq, Eq)]
pub struct Opened {
    pub header: Header,
    pub sender: UserId,
    pub body: Vec<u8>,
}

/// Who held a leaf in an epoch.
#[derive(Debug, Clone)]
struct Holder {
    user: UserId,
    signature_key: Vec<u8>,
    /// Their MLS credential, serialized, so a link can carry it on.
    credential: Vec<u8>,
}

/// Who held which leaf in an epoch.
type Roster = HashMap<u32, Holder>;

/// A reliable message this member's client refused because the group's
/// policy forbade it: the sender, the permission the sender lacked, and the
/// epoch it was judged under.
#[derive(Debug, Clone)]
pub struct AuditEntry {
    pub sender: UserId,
    pub rule: String,
    pub epoch: u64,
}

pub struct Group {
    mls: MlsGroup,
    id: GroupId,
    services: Services,
    policy: Policy,
    /// The reliable messages this client dropped under policy, in order.
    audit: Vec<AuditEntry>,
    /// The state key of every (stateful service, epoch) this device can read.
    keys: HashMap<(ServiceId, u64), StateKey>,
    /// From each epoch on, until the next entry.
    rosters: BTreeMap<u64, Roster>,
    /// The next seq this device writes, per service.
    seqs: HashMap<ServiceId, u64>,
    /// Whether the pending commit (ours, not yet confirmed) adds anyone.
    pending_adds: bool,
    /// The last `Change` [`process`](Group::process) judged against the policy.
    /// Only the tests read it.
    last_change: Option<Change>,
}

struct Epoch<'a>(&'a MlsGroup, &'a OpenMlsRustCrypto);

impl Exporter for Epoch<'_> {
    fn export(&self, label: &str, context: &[u8], len: usize) -> Result<Vec<u8>> {
        self.0.export_secret(self.1.crypto(), label, context, len).map_err(mls)
    }
}

fn extensions(services: &Services, policy: &Policy) -> Result<Extensions<GroupContext>> {
    let ours = [ExtensionType::Unknown(EXT_SERVICES), ExtensionType::Unknown(EXT_POLICY)];
    Extensions::from_vec(vec![
        Extension::Unknown(EXT_SERVICES, UnknownExtension(services.encode())),
        Extension::Unknown(EXT_POLICY, UnknownExtension(policy.encode())),
        Extension::RequiredCapabilities(RequiredCapabilitiesExtension::new(&ours, &[], &[])),
    ])
    .map_err(mls)
}

/// What a staged commit does, as the policy needs to see it. `user_at`
/// names the member at a leaf in the commit's epoch. Shared with servers,
/// which check commits against the same policy members do.
pub fn describe_commit(
    committer: &str,
    staged: &StagedCommit,
    user_at: impl Fn(u32) -> Result<UserId>,
    creds: &impl Credentials,
) -> Result<Change> {
    let mut proposals = Vec::new();
    for q in staged.queued_proposals() {
        let author = match q.sender() {
            Sender::Member(leaf) => user_at(leaf.u32())?,
            _ => return Err(Error::NotAllowed("proposals from outside the group".into())),
        };
        let p = match q.proposal() {
            Proposal::Add(add) => {
                let leaf = add.key_package().leaf_node();
                Change1::Add(creds.verify(leaf.credential(), leaf.signature_key().as_slice())?)
            }
            Proposal::Remove(rm) => Change1::Remove(user_at(rm.removed().u32())?),
            Proposal::GroupContextExtensions(gce) => {
                // Refuse a change that would leave the group without
                // readable Sigil extensions.
                read_extensions(gce.extensions())?;
                Change1::Extensions
            }
            Proposal::Update(_) => continue,
            other => return Err(Error::NotAllowed(format!("proposal {:?} is not used by Sigil", other.proposal_type()))),
        };
        proposals.push((author, p));
    }
    Ok(Change { committer: committer.to_string(), proposals, next: None })
}

/// A group's services and policy, from its GroupContext extensions.
pub fn read_extensions(ext: &Extensions<GroupContext>) -> Result<(Services, Policy)> {
    let find = |t: u16| match ext.unknown(t) {
        Some(UnknownExtension(bytes)) => Ok(bytes.as_slice()),
        None => Err(Error::Malformed("group without Sigil extensions")),
    };
    Ok((Services::decode(find(EXT_SERVICES)?)?, Policy::decode(find(EXT_POLICY)?)?))
}

fn parse_message(bytes: &[u8]) -> Result<MlsMessageBodyIn> {
    Ok(MlsMessageIn::tls_deserialize_exact(bytes).map_err(mls)?.extract())
}

impl Group {
    /// Start a group with `device` as its only member. The policy should
    /// name `device`'s user as owner, or nobody can change it.
    pub fn create(device: &Device, id: GroupId, services: Services, policy: Policy, creds: &impl Credentials) -> Result<Group> {
        let config = MlsGroupCreateConfig::builder()
            .ciphersuite(CIPHERSUITE)
            .wire_format_policy(WIRE)
            .use_ratchet_tree_extension(true)
            .capabilities(capabilities())
            .with_group_context_extensions(extensions(&services, &policy)?)
            .build();
        let mls = MlsGroup::new_with_group_id(&device.provider, &device.signer, &config, openmls::group::GroupId::from_slice(&id), device.credential.clone())
            .map_err(mls)?;
        Group::start(device, mls, creds)
    }

    /// Join from a Welcome. Every member's credential is verified first.
    pub fn join(device: &Device, welcome: &[u8], creds: &impl Credentials) -> Result<Group> {
        let MlsMessageBodyIn::Welcome(welcome) = parse_message(welcome)? else {
            return Err(Error::Malformed("welcome"));
        };
        let config = MlsGroupJoinConfig::builder().wire_format_policy(WIRE).use_ratchet_tree_extension(true).build();
        let mls = StagedWelcome::new_from_welcome(&device.provider, &config, welcome, None)
            .map_err(mls)?
            .into_group(&device.provider)
            .map_err(mls)?;
        Group::start(device, mls, creds)
    }

    fn start(device: &Device, mls: MlsGroup, creds: &impl Credentials) -> Result<Group> {
        let id: GroupId = mls.group_id().as_slice().try_into().map_err(|_| Error::Malformed("group id"))?;
        let (services, policy) = read_extensions(mls.extensions())?;
        let mut g = Group { mls, id, services, policy, audit: Vec::new(), keys: HashMap::new(), rosters: BTreeMap::new(), seqs: HashMap::new(), pending_adds: false, last_change: None };
        g.entered_epoch(device, creds)?;
        Ok(g)
    }

    pub fn id(&self) -> GroupId {
        self.id
    }

    pub fn epoch(&self) -> u64 {
        self.mls.epoch().as_u64()
    }

    pub fn services(&self) -> &Services {
        &self.services
    }

    pub fn policy(&self) -> &Policy {
        &self.policy
    }

    /// The reliable messages this client dropped because the policy forbade
    /// them, in the order they arrived.
    pub fn audit_log(&self) -> &[AuditEntry] {
        &self.audit
    }

    /// The people in the group now, with each one's leaves.
    pub fn people(&self) -> BTreeMap<UserId, Vec<u32>> {
        let mut out: BTreeMap<UserId, Vec<u32>> = BTreeMap::new();
        for (leaf, h) in self.roster_at(self.epoch()).into_iter().flatten() {
            out.entry(h.user.clone()).or_default().push(*leaf);
        }
        out
    }

    fn roster_at(&self, epoch: u64) -> Option<&Roster> {
        self.rosters.range(..=epoch).next_back().map(|(_, r)| r)
    }

    fn user_at(&self, epoch: u64, leaf: u32) -> Result<&Holder> {
        self.roster_at(epoch)
            .and_then(|r| r.get(&leaf))
            .ok_or_else(|| Error::Credential(format!("no member at leaf {leaf} in epoch {epoch}")))
    }

    fn own_leaf(&self) -> u32 {
        self.mls.own_leaf_index().u32()
    }

    /// Everything that follows a new epoch: policy and services from the
    /// GroupContext, the roster, and a state key per stateful service.
    fn entered_epoch(&mut self, device: &Device, creds: &impl Credentials) -> Result<()> {
        let (services, policy) = read_extensions(self.mls.extensions())?;
        let mut roster = Roster::new();
        for m in self.mls.members() {
            let user = creds.verify(&m.credential, &m.signature_key)?;
            let credential = m.credential.tls_serialize_detached().map_err(mls)?;
            roster.insert(m.index.u32(), Holder { user, signature_key: m.signature_key, credential });
        }
        let epoch = self.epoch();
        for (id, svc) in services.iter().filter(|(_, s)| s.kind == Kind::Stateful) {
            let key = StateKey::derive(&Epoch(&self.mls, &device.provider), svc)?;
            self.keys.insert((id, epoch), key);
        }
        self.services = services;
        self.policy = policy;
        self.rosters.insert(epoch, roster);
        Ok(())
    }

    // === Committing ===

    /// Add the devices whose KeyPackages these are. Their credentials are
    /// verified, and the policy checked, before anything is sent.
    pub fn add(&mut self, device: &Device, key_packages: &[Vec<u8>], creds: &impl Credentials) -> Result<Commit> {
        let mut kps = Vec::new();
        let mut proposals = Vec::new();
        for bytes in key_packages {
            let kp = KeyPackageIn::tls_deserialize_exact(bytes.as_slice())
                .map_err(mls)?
                .validate(device.provider.crypto(), ProtocolVersion::Mls10)
                .map_err(mls)?;
            let leaf = kp.leaf_node();
            let user = creds.verify(leaf.credential(), leaf.signature_key().as_slice())?;
            proposals.push((device.user.clone(), Change1::Add(user)));
            kps.push(kp);
        }
        self.policy.check(&Change { committer: device.user.clone(), proposals, next: None })?;
        let (commit, welcome, _) = self.mls.add_members(&device.provider, &device.signer, &kps).map_err(mls)?;
        self.pending_adds = true;
        Ok(Commit { commit: commit.tls_serialize_detached().map_err(mls)?, welcome: Some(welcome.tls_serialize_detached().map_err(mls)?) })
    }

    /// Remove every device of each of `users`.
    pub fn remove(&mut self, device: &Device, users: &[&str]) -> Result<Commit> {
        let roster = self.roster_at(self.epoch()).cloned().unwrap_or_default();
        let leaves: Vec<LeafNodeIndex> =
            roster.iter().filter(|(_, h)| users.contains(&h.user.as_str())).map(|(leaf, _)| LeafNodeIndex::new(*leaf)).collect();
        if leaves.is_empty() {
            return Err(Error::NotAllowed("none of them are in the group".into()));
        }
        let proposals = leaves.iter().map(|l| (device.user.clone(), Change1::Remove(roster[&l.u32()].user.clone()))).collect();
        self.policy.check(&Change { committer: device.user.clone(), proposals, next: None })?;
        let (commit, welcome, _) = self.mls.remove_members(&device.provider, &device.signer, &leaves).map_err(mls)?;
        self.pending_adds = false;
        Ok(Commit { commit: commit.tls_serialize_detached().map_err(mls)?, welcome: welcome.map(|w| w.tls_serialize_detached()).transpose().map_err(mls)? })
    }

    /// Replace the policy and services table.
    pub fn change(&mut self, device: &Device, services: Services, policy: Policy) -> Result<Commit> {
        self.policy.check(&Change { committer: device.user.clone(), proposals: vec![(device.user.clone(), Change1::Extensions)], next: Some(policy.clone()) })?;
        let (commit, welcome, _) =
            self.mls.update_group_context_extensions(&device.provider, extensions(&services, &policy)?, &device.signer).map_err(mls)?;
        self.pending_adds = false;
        Ok(Commit { commit: commit.tls_serialize_detached().map_err(mls)?, welcome: welcome.map(|w| w.tls_serialize_detached()).transpose().map_err(mls)? })
    }

    /// The policy commit of a ban: takes a copy of this group's policy,
    /// inserts `bans[user] = reason` into its v2 table, and returns
    /// `self.change(device, self.services.clone(), next)`, gated by
    /// `can_ban` in `check_v2`. The ban needs a second commit, the removal,
    /// and it cannot be built in the same call: a commit is built, the hub
    /// accepts it, and only then does `Group::confirm` move to the new
    /// epoch, so a second commit built before `confirm` conflicts with the
    /// pending one. The removal is the caller's next step: after the ban
    /// commit is confirmed, `remove(device, &[user])` — which already
    /// removes every device of the user.
    pub fn ban(&mut self, device: &Device, user: &str, reason: &str) -> Result<Commit> {
        let mut next = self.policy.clone();
        next.v2.as_mut().unwrap().bans.insert(user.to_string(), reason.to_string());
        self.change(device, self.services.clone(), next)
    }

    /// The policy commit of a manual unban: takes a copy of this group's
    /// policy, removes `bans[user]` from its v2 table, and returns
    /// `self.change(device, self.services.clone(), next)`, gated by the
    /// same `can_ban` in `check_v2` as the ban. A ban never expires, so
    /// this commit is the only way to lift one.
    pub fn unban(&mut self, device: &Device, user: &str) -> Result<Commit> {
        let mut next = self.policy.clone();
        next.v2.as_mut().unwrap().bans.remove(user);
        self.change(device, self.services.clone(), next)
    }

    /// A commit that only refreshes this device's keys: what `rotate_every`
    /// asks for.
    pub fn rotate(&mut self, device: &Device) -> Result<Commit> {
        let bundle = self.mls.self_update(&device.provider, &device.signer, LeafNodeParameters::default()).map_err(mls)?;
        self.pending_adds = false;
        Ok(Commit { commit: bundle.commit().tls_serialize_detached().map_err(mls)?, welcome: None })
    }

    /// The server accepted our commit: move to the new epoch. Returns the
    /// `link` records to store (spec §5.3).
    pub fn confirm(&mut self, device: &Device, creds: &impl Credentials) -> Result<Vec<Vec<u8>>> {
        self.mls.merge_pending_commit(&device.provider).map_err(mls)?;
        self.entered_epoch(device, creds)?;
        let adds = std::mem::take(&mut self.pending_adds);
        let ids: Vec<ServiceId> = self.services.iter().filter(|(_, s)| s.kind == Kind::Stateful).map(|(id, _)| id).collect();
        let mut links = Vec::new();
        for id in ids {
            if adds && self.policy.service(id).history == History::None {
                continue;
            }
            if let Some(link) = self.link(device, id)? {
                links.push(link);
            }
        }
        Ok(links)
    }

    /// The server refused our commit (another got there first).
    pub fn discard(&mut self, device: &Device) -> Result<()> {
        self.pending_adds = false;
        self.mls.clear_pending_commit(device.provider.storage()).map_err(mls)
    }

    /// A `link` record from the current epoch's key to the previous one's,
    /// if this device holds both. Any member may post a missing link.
    pub fn link(&mut self, device: &Device, service: ServiceId) -> Result<Option<Vec<u8>>> {
        let epoch = self.epoch();
        let Some(prev) = epoch.checked_sub(1).and_then(|p| self.keys.get(&(service, p))).cloned() else {
            return Ok(None);
        };
        let roster: Vec<record::RosterEntry> = self
            .roster_at(epoch - 1)
            .into_iter()
            .flatten()
            .map(|(leaf, h)| (*leaf, h.credential.clone(), h.signature_key.clone()))
            .collect();
        let body = record::link_body(epoch - 1, &prev, &roster);
        self.write(device, service, RecordKind::Link, &body).map(Some)
    }

    // === Receiving ===

    /// Process a commit or a reliable message from the server.
    pub fn process(&mut self, device: &Device, bytes: &[u8], creds: &impl Credentials) -> Result<Incoming> {
        let message: ProtocolMessage = match parse_message(bytes)? {
            MlsMessageBodyIn::PublicMessage(m) => m.into(),
            MlsMessageBodyIn::PrivateMessage(m) => m.into(),
            _ => return Err(Error::Malformed("protocol message")),
        };
        let processed = self.mls.process_message(&device.provider, message).map_err(mls)?;
        let sender = match processed.sender() {
            Sender::Member(leaf) => leaf.u32(),
            _ => return Err(Error::NotAllowed("only members may send".into())),
        };
        let epoch = self.epoch();
        let author = self.user_at(epoch, sender)?.user.clone();
        let aad = processed.aad().to_vec();
        match processed.into_content() {
            ProcessedMessageContent::ApplicationMessage(app) => {
                let service = u16::from_be_bytes(aad.get(..2).and_then(|a| a.try_into().ok()).ok_or(Error::Malformed("message service"))?);
                if self.services.get(service)?.kind != Kind::Reliable {
                    return Err(Error::NotAllowed(format!("service {service} is not reliable realtime")));
                }
                let may_send = match &self.policy.v2 {
                    Some(v2) => permissions::roles::can(v2, &author, permissions::Permission::SendMessage),
                    None => self.policy.service(service).may_send.contains(self.policy.role_of(&author)),
                };
                if !may_send {
                    // A reliable message the policy forbids is dropped, and the
                    // drop is recorded: the sender, the bit they lacked, the epoch.
                    self.audit.push(AuditEntry { sender: author.clone(), rule: "SendMessage".into(), epoch });
                    return Err(Error::NotAllowed(format!("{author} may not send on {service}")));
                }
                Ok(Incoming::Message { service, sender: author, bytes: app.into_bytes() })
            }
            ProcessedMessageContent::StagedCommitMessage(staged) => {
                let change = describe_commit(&author, &staged, |leaf| Ok(self.user_at(epoch, leaf)?.user.clone()), creds)?;
                // A commit that rewrites the group-context extensions carries
                // the new policy; the departing policy is judged with it in view.
                let next = staged.queued_proposals().find_map(|q| match q.proposal() {
                    Proposal::GroupContextExtensions(gce) => Some(read_extensions(gce.extensions()).ok().map(|(_, p)| p)),
                    _ => None,
                }).flatten();
                let change = Change { committer: change.committer, proposals: change.proposals, next };
                self.last_change = Some(change.clone());
                self.policy.check(&change)?;
                let removed = staged.self_removed();
                self.mls.merge_staged_commit(&device.provider, *staged).map_err(mls)?;
                if removed {
                    return Ok(Incoming::Removed);
                }
                self.entered_epoch(device, creds)?;
                Ok(Incoming::Epoch(self.epoch()))
            }
            _ => Err(Error::NotAllowed("only commits and application messages are accepted".into())),
        }
    }

    // === Sending ===

    fn write(&mut self, device: &Device, service: ServiceId, kind: RecordKind, body: &[u8]) -> Result<Vec<u8>> {
        let epoch = self.epoch();
        let sender = self.own_leaf();
        let key = self.keys.get(&(service, epoch)).ok_or(Error::NoKey { service, epoch })?;
        let seq = self.seqs.entry(service).or_insert(0);
        let header = Header { kind, group: self.id, epoch, service, sender, seq: *seq };
        let out = record::seal(&header, key, body, &device.signer)?;
        *seq += 1;
        Ok(out)
    }

    fn may_send(&self, device: &Device, service: ServiceId, kind: Kind, now: u64) -> Result<()> {
        let svc = self.services.get(service)?;
        if svc.kind != kind {
            return Err(Error::NotAllowed(format!("{} is not a {kind:?} service", svc.name)));
        }
        if let Some(v2) = &self.policy.v2 {
            // A v2 timeout refuses this member's outgoing traffic until the
            // expiry passes; the owner is never timed out.
            if device.user != v2.owner {
                if let Some(&expiry) = v2.timeouts.get(&device.user) {
                    if now < expiry {
                        return Err(Error::NotAllowed(format!(
                            "That member is timed out until {expiry}; only a member with the Timeout Members permission, senior to them, can lift the timeout."
                        )));
                    }
                }
            }
        }
        if !self.policy.service(service).may_send.contains(self.policy.role_of(&device.user)) {
            return Err(Error::NotAllowed(format!("{} may not send on {}", device.user, svc.name)));
        }
        Ok(())
    }

    fn now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0)
    }

    /// Seal a data record for a stateful service, for the server to store.
    pub fn seal(&mut self, device: &Device, service: ServiceId, body: &[u8]) -> Result<Vec<u8>> {
        self.seal_at(device, service, body, Self::now())
    }

    /// As `seal`, at a known time (unix seconds).
    pub fn seal_at(&mut self, device: &Device, service: ServiceId, body: &[u8], now: u64) -> Result<Vec<u8>> {
        self.may_send(device, service, Kind::Stateful, now)?;
        self.write(device, service, RecordKind::Data, body)
    }

    /// Seal a protocol record (checkpoint or cosign) for a stateful service.
    pub fn seal_kind(&mut self, device: &Device, service: ServiceId, kind: RecordKind, body: &[u8]) -> Result<Vec<u8>> {
        self.seal_kind_at(device, service, kind, body, Self::now())
    }

    /// As `seal_kind`, at a known time (unix seconds).
    pub fn seal_kind_at(&mut self, device: &Device, service: ServiceId, kind: RecordKind, body: &[u8], now: u64) -> Result<Vec<u8>> {
        self.may_send(device, service, Kind::Stateful, now)?;
        self.write(device, service, kind, body)
    }

    /// Open a stored record. A `link` record also teaches this device the
    /// earlier epoch's key and roster, so following links walks back through
    /// history, verifying as it goes.
    pub fn open(&mut self, bytes: &[u8], creds: &impl Credentials) -> Result<Opened> {
        let parsed = record::parse(bytes)?;
        let h = parsed.header;
        if h.group != self.id {
            return Err(Error::Malformed("record from another group"));
        }
        let key = self.keys.get(&(h.service, h.epoch)).ok_or(Error::NoKey { service: h.service, epoch: h.epoch })?.clone();
        let holder = self.user_at(h.epoch, h.sender)?.clone();
        let (header, body) = record::open(bytes, &key, &holder.signature_key)?;
        if header.kind == RecordKind::Link {
            self.learn_link(header, &body, creds)?;
        }
        Ok(Opened { header, sender: holder.user, body })
    }

    fn learn_link(&mut self, header: Header, body: &[u8], creds: &impl Credentials) -> Result<()> {
        let (epoch, prev, entries) = record::parse_link(body)?;
        if epoch >= header.epoch {
            return Err(Error::Malformed("link forward in time"));
        }
        if let std::collections::btree_map::Entry::Vacant(slot) = self.rosters.entry(epoch) {
            let mut roster = Roster::new();
            for (leaf, credential, signature_key) in entries {
                let parsed = Credential::tls_deserialize_exact(credential.as_slice()).map_err(mls)?;
                let user = creds.verify(&parsed, &signature_key)?;
                roster.insert(leaf, Holder { user, signature_key, credential });
            }
            slot.insert(roster);
        }
        self.keys.entry((header.service, epoch)).or_insert(prev);
        Ok(())
    }

    /// Whether this device can read `service` records from `epoch`.
    pub fn holds_key(&self, service: ServiceId, epoch: u64) -> bool {
        self.keys.contains_key(&(service, epoch))
    }

    /// Encrypt a reliable realtime message (an MLS application message).
    pub fn send(&mut self, device: &Device, service: ServiceId, bytes: &[u8]) -> Result<Vec<u8>> {
        self.send_at(device, service, bytes, Self::now())
    }

    /// As `send`, at a known time (unix seconds).
    pub fn send_at(&mut self, device: &Device, service: ServiceId, bytes: &[u8], now: u64) -> Result<Vec<u8>> {
        self.may_send(device, service, Kind::Reliable, now)?;
        self.mls.set_aad(service.to_be_bytes().to_vec());
        let out = self.mls.create_message(&device.provider, &device.signer, bytes).map_err(mls)?;
        self.mls.set_aad(Vec::new());
        out.tls_serialize_detached().map_err(mls)
    }

    /// The current epoch's SFrame base key for a lossy service.
    pub fn sframe_base(&self, device: &Device, service: ServiceId) -> Result<[u8; 16]> {
        keys::sframe_base(&Epoch(&self.mls, &device.provider), self.services.get(service)?)
    }

    /// A signed GroupInfo with the ratchet tree, for the server to start
    /// following the group from (spec §8).
    pub fn group_info(&self, device: &Device) -> Result<Vec<u8>> {
        self.mls.export_group_info(device.provider.crypto(), &device.signer, true).map_err(mls)?.tls_serialize_detached().map_err(mls)
    }

    /// This device's leaf index in the group.
    pub fn leaf(&self) -> u32 {
        self.own_leaf()
    }

    /// MLS's epoch authenticator: members who compare it out of band and
    /// match are in the same group (spec §4.3).
    pub fn epoch_authenticator(&self) -> Vec<u8> {
        self.mls.epoch_authenticator().as_slice().to_vec()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::{PolicyV2, Role, RoleV2, ServicePolicy, ServiceV2};
    use permissions::Permission;
    use crate::service::Service;

    const NOTES: ServiceId = 1;
    const PRESENCE: ServiceId = 2;
    const VOICE: ServiceId = 3;
    const SECRET: ServiceId = 4;

    fn services() -> Services {
        Services::new()
            .with(NOTES, Service::new("notes", Kind::Stateful, 1).unwrap())
            .unwrap()
            .with(PRESENCE, Service::new("presence", Kind::Reliable, 1).unwrap())
            .unwrap()
            .with(VOICE, Service::new("voice", Kind::Lossy, 1).unwrap())
            .unwrap()
            .with(SECRET, Service::new("secret", Kind::Stateful, 1).unwrap())
            .unwrap()
    }

    fn policy() -> Policy {
        let mut p = Policy::new("alice");
        p.services.insert(SECRET, ServicePolicy { history: History::None, ..Default::default() });
        p
    }

    /// Alice's group with Bob in it, both at the same epoch.
    fn pair() -> (Device, Group, Device, Group) {
        let alice = Device::new("alice").unwrap();
        let bob = Device::new("bob").unwrap();
        let mut a = Group::create(&alice, [1; 16], services(), policy(), &Unverified).unwrap();
        let c = a.add(&alice, &[bob.key_package().unwrap()], &Unverified).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        let b = Group::join(&bob, c.welcome.as_ref().unwrap(), &Unverified).unwrap();
        (alice, a, bob, b)
    }

    #[test]
    fn members_share_epoch_keys_and_authenticator() {
        let (alice, a, bob, b) = pair();
        assert_eq!(a.epoch(), 1);
        assert_eq!(b.epoch(), 1);
        assert_eq!(a.epoch_authenticator(), b.epoch_authenticator());
        assert_eq!(a.sframe_base(&alice, VOICE).unwrap(), b.sframe_base(&bob, VOICE).unwrap());
        assert_eq!(a.keys[&(NOTES, 1)], b.keys[&(NOTES, 1)]);
        assert_ne!(a.keys[&(NOTES, 1)], a.keys[&(SECRET, 1)]);
        assert_eq!(b.people().keys().cloned().collect::<Vec<_>>(), ["alice", "bob"]);
    }

    #[test]
    fn records_open_for_members_and_name_their_writer() {
        let (alice, mut a, bob, mut b) = pair();
        let rec = b.seal(&bob, NOTES, b"from bob").unwrap();
        let opened = a.open(&rec, &Unverified).unwrap();
        assert_eq!((opened.sender.as_str(), opened.body.as_slice()), ("bob", b"from bob".as_slice()));
        assert_eq!(opened.header.seq, 0);
        assert_eq!(b.seal(&bob, NOTES, b"again").map(|r| record::parse(&r).unwrap().header.seq), Ok(1));
        // Kinds are enforced: a record can't go out on a realtime service.
        assert!(a.seal(&alice, PRESENCE, b"x").is_err());
    }

    #[test]
    fn reliable_messages_carry_their_service() {
        let (alice, mut a, bob, mut b) = pair();
        let m = a.send(&alice, PRESENCE, b"typing").unwrap();
        assert_eq!(
            b.process(&bob, &m, &Unverified).unwrap(),
            Incoming::Message { service: PRESENCE, sender: "alice".into(), bytes: b"typing".to_vec() }
        );
        assert!(a.send(&alice, NOTES, b"x").is_err());
    }

    #[test]
    fn a_removed_member_cannot_read_what_follows() {
        let (alice, mut a, bob, mut b) = pair();
        let c = a.remove(&alice, &["bob"]).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        assert_eq!(b.process(&bob, &c.commit, &Unverified).unwrap(), Incoming::Removed);
        let after = a.seal(&alice, NOTES, b"after bob").unwrap();
        assert_eq!(b.open(&after, &Unverified), Err(Error::NoKey { service: NOTES, epoch: 2 }));
    }

    #[test]
    fn members_refuse_a_commit_the_policy_forbids() {
        let (alice, mut a, bob, mut b) = pair();
        let carol = Device::new("carol").unwrap();
        // Bob's own check stops him first…
        assert!(matches!(b.add(&bob, &[carol.key_package().unwrap()], &Unverified), Err(Error::NotAllowed(_))));
        // …and if he goes around it, Alice refuses the commit.
        let kp = KeyPackageIn::tls_deserialize_exact(carol.key_package().unwrap().as_slice())
            .unwrap()
            .validate(bob.provider.crypto(), ProtocolVersion::Mls10)
            .unwrap();
        let (commit, _, _) = b.mls.add_members(&bob.provider, &bob.signer, &[kp]).unwrap();
        let bytes = commit.tls_serialize_detached().unwrap();
        assert!(matches!(a.process(&alice, &bytes, &Unverified), Err(Error::NotAllowed(_))));
        assert_eq!(a.epoch(), 1);
        // Once Alice makes Bob an admin, the same kind of commit goes through.
        let mut p = a.policy().clone();
        p.roles.insert("bob".into(), Role::Admin);
        let c = a.change(&alice, services(), p).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        b.discard(&bob).unwrap();
        assert_eq!(b.process(&bob, &c.commit, &Unverified).unwrap(), Incoming::Epoch(2));
        assert!(b.add(&bob, &[carol.key_package().unwrap()], &Unverified).is_ok());
    }

    #[test]
    fn history_follows_links_back_unless_the_service_says_none() {
        let alice = Device::new("alice").unwrap();
        let bob = Device::new("bob").unwrap();
        let mut a = Group::create(&alice, [2; 16], services(), policy(), &Unverified).unwrap();
        let old_note = a.seal(&alice, NOTES, b"before bob").unwrap();
        let old_secret = a.seal(&alice, SECRET, b"before bob").unwrap();
        let c = a.add(&alice, &[bob.key_package().unwrap()], &Unverified).unwrap();
        let links = a.confirm(&alice, &Unverified).unwrap();
        // One link: notes keeps history, secret doesn't.
        assert_eq!(links.len(), 1);
        assert_eq!(record::parse(&links[0]).unwrap().header.service, NOTES);
        let mut b = Group::join(&bob, c.welcome.as_ref().unwrap(), &Unverified).unwrap();
        assert_eq!(b.open(&old_note, &Unverified), Err(Error::NoKey { service: NOTES, epoch: 0 }));
        assert_eq!(b.open(&links[0], &Unverified).unwrap().header.kind, RecordKind::Link);
        let opened = b.open(&old_note, &Unverified).unwrap();
        assert_eq!((opened.sender.as_str(), opened.body.as_slice()), ("alice", b"before bob".as_slice()));
        assert_eq!(b.open(&old_secret, &Unverified), Err(Error::NoKey { service: SECRET, epoch: 0 }));
    }

    #[test]
    fn a_refused_commit_can_be_discarded() {
        let (alice, mut a, _bob, _b) = pair();
        a.rotate(&alice).unwrap();
        a.discard(&alice).unwrap();
        assert_eq!(a.epoch(), 1);
        a.rotate(&alice).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        assert_eq!(a.epoch(), 2);
    }

    /// A group policy carrying the version-2 named-role table: `alice` owns
    /// it, `bob` holds the `Moderator` role (which grants `ManageMembers` and
    /// `ManageRoles`, position 1), and everyone else sits at the baseline
    /// (no roles).
    fn v2_policy() -> Policy {
        let mut v = PolicyV2::new("alice");
        v.roles.insert(
            "Moderator".into(),
            RoleV2 {
                permissions: Permission::ManageMembers.bit() | Permission::ManageRoles.bit(),
                position: 1,
            },
        );
        v.assigned.insert("bob".into(), Vec::from(["Moderator".into()]));
        Policy { v2: Some(v), ..Policy::new("alice") }
    }

    /// Alice's group with four in it at the same epoch, under `base`: `alice`
    /// owns it, and `bob`, `carol` and `dave` are members.
    fn v2_group_with(base: Policy) -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let alice = Device::new("alice").unwrap();
        let bob = Device::new("bob").unwrap();
        let carol = Device::new("carol").unwrap();
        let dave = Device::new("dave").unwrap();
        let mut a = Group::create(&alice, [9; 16], services(), base, &Unverified).unwrap();
        let join = |g: &mut Group, dev: &Device, member: &Device| {
            let c = g.add(dev, &[member.key_package().unwrap()], &Unverified).unwrap();
            g.confirm(dev, &Unverified).unwrap();
            let joined = Group::join(member, c.welcome.as_ref().unwrap(), &Unverified).unwrap();
            (joined, c.commit)
        };
        // A member who joined earlier only learns of a later join by processing its commit, so each commit goes to every
        // member already in; otherwise their view of the roster stays at the epoch they joined in.
        let (mut b, _) = join(&mut a, &alice, &bob);
        let (mut c, carol_in) = join(&mut a, &alice, &carol);
        b.process(&bob, &carol_in, &Unverified).unwrap();
        let (d, dave_in) = join(&mut a, &alice, &dave);
        b.process(&bob, &dave_in, &Unverified).unwrap();
        c.process(&carol, &dave_in, &Unverified).unwrap();
        (alice, a, bob, b, carol, c, dave, d)
    }

    fn v2_group() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        v2_group_with(v2_policy())
    }

    /// The `v2_policy` group, with `dave` already banned in the departing
    /// policy (seat removal is a separate concern; the gate sees only the
    /// table). The ban lands as a policy commit after `dave` is seated.
    /// `bob` carries no moderation bits here.
    fn v2_group_with_ban() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let (alice, a, bob, b, carol, c, dave, d) = v2_group_with(v2_policy());
        ban_dave(v2_policy(), alice, a, bob, b, carol, c, dave, d)
    }

    /// As `v2_group_with_ban`, but `bob`'s `Moderator` also carries
    /// `BanMembers` and `TimeoutMembers`, so his unban passes the same
    /// `can_ban` gate.
    fn v2_group_with_ban_and_bits() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let mut base = v2_policy();
        let v = base.v2.as_mut().unwrap();
        v.roles.get_mut("Moderator").unwrap().permissions
            |= Permission::BanMembers.bit() | Permission::TimeoutMembers.bit();
        let (alice, a, bob, b, carol, c, dave, d) = v2_group_with(base.clone());
        ban_dave(base, alice, a, bob, b, carol, c, dave, d)
    }

    /// Commit a ban of `dave` on top of `base` (the owner's call) and carry
    /// it to every member, so the policy each departs with holds the ban.
    fn ban_dave(
        base: Policy,
        alice: Device, mut a: Group,
        bob: Device, mut b: Group,
        carol: Device, mut c: Group,
        dave: Device, mut d: Group,
    ) -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let mut next = base;
        next.v2.as_mut().unwrap().bans.insert("dave".into(), "rude".into());
        let commit = a.change(&alice, services(), next).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        b.process(&bob, &commit.commit, &Unverified).unwrap();
        c.process(&carol, &commit.commit, &Unverified).unwrap();
        d.process(&dave, &commit.commit, &Unverified).unwrap();
        (alice, a, bob, b, carol, c, dave, d)
    }

    /// The `v2_policy` group, with `dave` already timed out in the
    /// departing policy. `bob` carries no moderation bits here.
    fn v2_group_with_timeout() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let mut base = v2_policy();
        base.v2.as_mut().unwrap().timeouts.insert("dave".into(), 2_000_000_000);
        v2_group_with(base)
    }

    /// As `v2_group_with_timeout`, but `bob`'s `Moderator` also carries the
    /// moderation bits, so his clear-timeout passes the same `can_timeout`
    /// gate.
    fn v2_group_with_timeout_and_bits() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let mut base = v2_policy();
        let v = base.v2.as_mut().unwrap();
        v.roles.get_mut("Moderator").unwrap().permissions
            |= Permission::BanMembers.bit() | Permission::TimeoutMembers.bit();
        v.timeouts.insert("dave".into(), 2_000_000_000);
        v2_group_with(base)
    }

    /// The `v2_policy` group, with the `Moderator` role also carrying the
    /// moderation bits `BanMembers` and `TimeoutMembers`.
    fn v2_group_with_bits() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        let mut base = v2_policy();
        let role = base.v2.as_mut().unwrap().roles.get_mut("Moderator").unwrap();
        role.permissions |= Permission::BanMembers.bit() | Permission::TimeoutMembers.bit();
        v2_group_with(base)
    }

    /// A plain member of a v2 group (no roles) has no `ManageMembers` bit, so the policy refuses their add.
    #[test]
    fn v2_unassigned_member_cannot_add() {
        let (_alice, _a, _bob, _b, carol, mut c, _dave, _d) = v2_group();
        let erin = Device::new("erin").unwrap();
        assert!(matches!(c.add(&carol, &[erin.key_package().unwrap()], &Unverified), Err(Error::NotAllowed(_))));
    }

    /// The ladder's six most important refusals each name the rule they
    /// failed and who may do the thing: a plain member's add and removal of
    /// a peer, a Moderator changing a role beyond their rank, a plain
    /// member's ban, and a timed-out member's send (the hub's matching
    /// refusal is pinned in sigil-server's `v2_hub_post_refusal_names_the_rule`).
    /// The assertions pin the permission names, not the whole sentences.
    #[test]
    fn v2_refusals_say_what_is_refused_and_who_may() {
        const T: u64 = 2_000_000_000;
        let (_alice, _a, bob, mut b, carol, mut c, dave, mut d) = v2_group();
        // carol holds no roles, so no `ManageMembers` bit: the door refuses
        // her add ...
        let erin = Device::new("erin").unwrap();
        let Err(Error::NotAllowed(msg)) = c.add(&carol, &[erin.key_package().unwrap()], &Unverified) else {
            panic!("carol's add should be refused");
        };
        assert!(msg.contains("Manage Members"), "{msg}");
        // ... and her removal of a peer at her own rank.
        let Err(Error::NotAllowed(msg)) = c.remove(&carol, &["dave"]) else {
            panic!("carol's remove should be refused");
        };
        assert!(msg.contains("Manage Members"), "{msg}");
        // bob holds `ManageRoles`, but the departing table lacks a role
        // carrying `ManageSpaceSettings`, and a fresh role sits at the
        // bottom of the ladder: his change is refused by the rank gate.
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().roles.insert(
            "Space".into(),
            RoleV2 { permissions: Permission::ManageSpaceSettings.bit(), position: 1 },
        );
        let Err(Error::NotAllowed(msg)) = b.change(&bob, services(), next) else {
            panic!("bob's role change should be refused");
        };
        assert!(msg.contains("senior to that role"), "{msg}");
        // A plain member may not ban: the `BanMembers` bit is named.
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().bans.insert("dave".into(), "rude".into());
        let Err(Error::NotAllowed(msg)) = c.change(&carol, services(), next) else {
            panic!("carol's ban should be refused");
        };
        assert!(msg.contains("Ban Members"), "{msg}");
        // A timed-out member's send names the rule that lifts the timeout.
        let mut base = v2_policy();
        base.v2.as_mut().unwrap().timeouts.insert("dave".into(), T);
        let (_, _, _, _, _, _, dave, mut d) = v2_group_with(base);
        let Err(Error::NotAllowed(msg)) = d.seal_at(&dave, NOTES, b"muted", T - 1) else {
            panic!("dave's timed-out send should be refused");
        };
        assert!(msg.contains("timed out"), "{msg}");
        assert!(msg.contains("Timeout Members"), "{msg}");
    }

    /// The `Moderator` role carries `ManageMembers`, so bob may add someone.
    #[test]
    fn v2_moderator_can_add() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let erin = Device::new("erin").unwrap();
        assert!(b.add(&bob, &[erin.key_package().unwrap()], &Unverified).is_ok());
    }

    /// Peers outrank each other by nothing: carol (no roles) may not remove dave.
    #[test]
    fn v2_peer_cannot_remove_peer() {
        let (_alice, _a, _bob, _b, carol, mut c, _dave, _d) = v2_group();
        assert!(matches!(c.remove(&carol, &["dave"]), Err(Error::NotAllowed(_))));
    }

    /// The `Moderator` role outranks the baseline, so bob may remove a plain member.
    #[test]
    fn v2_senior_removes_junior() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        assert!(b.remove(&bob, &["carol"]).is_ok());
    }

    /// Nobody may ban the owner: the owner is moved by transfer, never by
    /// a ban.
    #[test]
    fn v2_nobody_bans_the_owner() {
        let (alice, mut a, bob, mut b, _carol, mut c, _dave, _d) = v2_group_with_bits();
        for (dev, g) in [(alice, &mut a), (bob, &mut b)] {
            let mut next = v2_policy();
            next.v2.as_mut().unwrap().bans.insert("alice".into(), "owner".into());
            assert!(matches!(g.change(&dev, services(), next), Err(Error::NotAllowed(_))));
            g.discard(&dev).unwrap();
        }
    }

    /// The `BanMembers` bit, strictly senior to the target: bob (carrying
    /// it) may ban plain members, and a plain member may not.
    #[test]
    fn v2_ban_needs_the_bit_and_rank() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with_bits();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().bans.insert("carol".into(), "rude".into());
        assert!(b.change(&bob, services(), next.clone()).is_ok());
        b.discard(&bob).unwrap();
        assert!(matches!(c.change(&carol, services(), next), Err(Error::NotAllowed(_))));
    }

    /// The bit alone is not enough at a peer's rank: dave holds
    /// `Moderator` with `BanMembers`, yet bob may not ban dave.
    #[test]
    fn v2_moderator_cannot_ban_a_peer() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with_bits();
        let mut next = v2_policy();
        let v = next.v2.as_mut().unwrap();
        v.roles.get_mut("Moderator").unwrap().permissions
            |= Permission::BanMembers.bit() | Permission::TimeoutMembers.bit();
        v.assigned.insert("dave".into(), Vec::from(["Moderator".into()]));
        v.bans.insert("dave".into(), "peer".into());
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// Removing a ban — the manual unban — is a policy commit the same
    /// `can_ban` gate decides: bob (carrying the bit) may unban dave.
    #[test]
    fn v2_unban_needs_can_ban() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with_ban_and_bits();
        let next = v2_policy();
        assert!(b.change(&bob, services(), next).is_ok());
    }

    /// Without the `BanMembers` bit bob may not unban either: the same gate
    /// covers adding and removing a ban.
    #[test]
    fn v2_unban_needs_the_bit() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with_ban();
        let next = v2_policy();
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// `dave` sits in the departing policy's `bans`, so the add of his key
    /// package is refused even though bob holds `ManageMembers`: a ban never
    /// expires and is lifted only by a policy commit.
    #[test]
    fn v2_banned_user_cannot_be_added() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with_ban();
        let dave2 = Device::new("dave").unwrap();
        assert!(matches!(b.add(&bob, &[dave2.key_package().unwrap()], &Unverified), Err(Error::NotAllowed(_))));
    }

    /// A user who is both banned and timed out is refused as banned: with only
    /// the timeout the same add passes (a timeout never gates an add), so the
    /// refusal can only be the `bans` entry.
    #[test]
    fn v2_ban_wins_over_timeout() {
        let erin = Device::new("erin").unwrap();
        let mut both = v2_policy();
        let v = both.v2.as_mut().unwrap();
        v.bans.insert("erin".into(), "spam".into());
        v.timeouts.insert("erin".into(), u64::MAX);
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with(both);
        assert!(matches!(b.add(&bob, &[erin.key_package().unwrap()], &Unverified), Err(Error::NotAllowed(_))));

        let mut only_timeout = v2_policy();
        only_timeout.v2.as_mut().unwrap().timeouts.insert("erin".into(), u64::MAX);
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with(only_timeout);
        assert!(b.add(&bob, &[erin.key_package().unwrap()], &Unverified).is_ok());
    }

    /// The same add passes once the `bans` entry is gone: the ban's refusal
    /// is the entry itself, not anything about `dave` or bob.
    #[test]
    fn v2_unbanned_user_can_be_added() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let dave2 = Device::new("dave").unwrap();
        assert!(b.add(&bob, &[dave2.key_package().unwrap()], &Unverified).is_ok());
    }

    /// The ban: the owner's policy commit, confirmed, then the removal
    /// commit that `ban` leaves to the caller. `bob` sits with two
    /// devices; the removal takes both, the roster holds none of his
    /// leaves, and his add is refused by the `bans` entry.
    #[test]
    fn v2_ban_is_a_policy_commit_then_removal() {
        let (alice, mut a, bob, mut b, carol, mut c, dave, mut d) = v2_group();
        let bob2 = Device::new("bob").unwrap();
        let c2 = a.add(&alice, &[bob2.key_package().unwrap()], &Unverified).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        let mut b2 = Group::join(&bob2, c2.welcome.as_ref().unwrap(), &Unverified).unwrap();
        b.process(&bob, &c2.commit, &Unverified).unwrap();
        c.process(&carol, &c2.commit, &Unverified).unwrap();
        d.process(&dave, &c2.commit, &Unverified).unwrap();

        let ban = a.ban(&alice, "bob", "rude").unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        b.process(&bob, &ban.commit, &Unverified).unwrap();
        b2.process(&bob2, &ban.commit, &Unverified).unwrap();
        c.process(&carol, &ban.commit, &Unverified).unwrap();
        d.process(&dave, &ban.commit, &Unverified).unwrap();

        let out = a.remove(&alice, &["bob"]).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        assert_eq!(b.process(&bob, &out.commit, &Unverified).unwrap(), Incoming::Removed);
        assert_eq!(b2.process(&bob2, &out.commit, &Unverified).unwrap(), Incoming::Removed);
        c.process(&carol, &out.commit, &Unverified).unwrap();
        d.process(&dave, &out.commit, &Unverified).unwrap();

        assert!(!a.people().contains_key("bob"));
        let bob3 = Device::new("bob").unwrap();
        assert!(matches!(a.add(&alice, &[bob3.key_package().unwrap()], &Unverified), Err(Error::NotAllowed(_))));
    }

    /// A plain member's `ban` is refused at the door: no `BanMembers`.
    #[test]
    fn v2_plain_member_cannot_ban() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        assert!(matches!(b.ban(&bob, "dave", "rude"), Err(Error::NotAllowed(_))));
    }

    /// The ban is reversed only by the manual unban commit: ban `bob`,
    /// confirm, remove his seat, confirm, unban, confirm — then a fresh
    /// key package for `bob` is added and he is a member again.
    #[test]
    fn v2_unban_reopens_the_door() {
        let (alice, mut a, bob, mut b, carol, mut c, dave, mut d) = v2_group();
        let bob2 = Device::new("bob").unwrap();
        let c2 = a.add(&alice, &[bob2.key_package().unwrap()], &Unverified).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        let mut b2 = Group::join(&bob2, c2.welcome.as_ref().unwrap(), &Unverified).unwrap();
        b.process(&bob, &c2.commit, &Unverified).unwrap();
        c.process(&carol, &c2.commit, &Unverified).unwrap();
        d.process(&dave, &c2.commit, &Unverified).unwrap();

        let ban = a.ban(&alice, "bob", "rude").unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        b.process(&bob, &ban.commit, &Unverified).unwrap();
        b2.process(&bob2, &ban.commit, &Unverified).unwrap();
        c.process(&carol, &ban.commit, &Unverified).unwrap();
        d.process(&dave, &ban.commit, &Unverified).unwrap();

        let out = a.remove(&alice, &[&"bob".to_string()]).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        assert_eq!(b.process(&bob, &out.commit, &Unverified).unwrap(), Incoming::Removed);
        assert_eq!(b2.process(&bob2, &out.commit, &Unverified).unwrap(), Incoming::Removed);
        c.process(&carol, &out.commit, &Unverified).unwrap();
        d.process(&dave, &out.commit, &Unverified).unwrap();

        let unban = a.unban(&alice, "bob").unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        c.process(&carol, &unban.commit, &Unverified).unwrap();
        d.process(&dave, &unban.commit, &Unverified).unwrap();

        let bob3 = Device::new("bob").unwrap();
        let in3 = a.add(&alice, &[bob3.key_package().unwrap()], &Unverified).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        assert!(a.people().contains_key("bob"));
        let bob3g = Group::join(&bob3, in3.welcome.as_ref().unwrap(), &Unverified).unwrap();
        assert!(bob3g.people().contains_key("bob"));
        c.process(&carol, &in3.commit, &Unverified).unwrap();
        d.process(&dave, &in3.commit, &Unverified).unwrap();
        assert!(c.people().contains_key("bob"));
        assert!(d.people().contains_key("bob"));
    }

    /// A timed-out member's outgoing records are refused until the expiry
    /// passes, and accepted once it does.
    #[test]
    fn v2_timed_out_member_cannot_send_until_expiry() {
        const T: u64 = 2_000_000_000;
        let mut base = v2_policy();
        base.v2.as_mut().unwrap().timeouts.insert("bob".into(), T);
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with(base.clone());
        assert_eq!(
            match b.seal_at(&bob, NOTES, b"muted", T - 1) {
                Err(Error::NotAllowed(why)) => why,
                other => panic!("expected NotAllowed, got {other:?}"),
            },
            "That member is timed out until 2000000000; only a member with the Timeout Members permission, senior to them, can lift the timeout."
        );
        assert!(b.seal_at(&bob, NOTES, b"back", T).is_ok());
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with(base);
        assert!(matches!(b.send_at(&bob, PRESENCE, b"typing", T - 1), Err(Error::NotAllowed(_))));
        assert!(b.send_at(&bob, PRESENCE, b"typing", T).is_ok());
    }

    /// The owner is never refused by a timeout, even one named for them.
    #[test]
    fn v2_owner_is_never_timed_out() {
        const T: u64 = 2_000_000_000;
        let mut base = v2_policy();
        base.v2.as_mut().unwrap().timeouts.insert("alice".into(), T);
        let (alice, mut a, _bob, _b, _carol, _c, _dave, _d) = v2_group_with(base);
        assert!(a.seal_at(&alice, NOTES, b"the owner", T - 1).is_ok());
        assert!(a.send_at(&alice, PRESENCE, b"the owner", T - 1).is_ok());
    }

    /// A member without the `BanMembers` bit cannot unban either: the
    /// removal of the `bans` entry is judged by the same `can_ban` gate as
    /// its addition, against the departing policy.
    #[test]
    fn v2_plain_member_cannot_unban() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with_ban();
        assert!(matches!(b.unban(&bob, "dave"), Err(Error::NotAllowed(_))));
    }

    /// Nobody may time out the owner.
    #[test]
    fn v2_nobody_times_out_the_owner() {
        let (alice, mut a, bob, mut b, _carol, mut c, _dave, _d) = v2_group_with_bits();
        for (dev, g) in [(alice, &mut a), (bob, &mut b)] {
            let mut next = v2_policy();
            next.v2.as_mut().unwrap().timeouts.insert("alice".into(), 2_000_000_000);
            assert!(matches!(g.change(&dev, services(), next), Err(Error::NotAllowed(_))));
            g.discard(&dev).unwrap();
        }
    }

    /// The `TimeoutMembers` bit, strictly senior to the target: bob (carrying
    /// it) may time out a plain member, and a plain member may not.
    #[test]
    fn v2_timeout_needs_the_bit_and_rank() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with_bits();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().timeouts.insert("carol".into(), 2_000_000_000);
        assert!(b.change(&bob, services(), next.clone()).is_ok());
        b.discard(&bob).unwrap();
        assert!(matches!(c.change(&carol, services(), next), Err(Error::NotAllowed(_))));
    }

    /// The bit alone is not enough at a peer's rank: dave holds `Moderator`
    /// with `TimeoutMembers`, yet bob may not time dave out.
    #[test]
    fn v2_moderator_cannot_timeout_a_peer() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group_with_bits();
        let mut next = v2_policy();
        let v = next.v2.as_mut().unwrap();
        v.roles.get_mut("Moderator").unwrap().permissions
            |= Permission::BanMembers.bit() | Permission::TimeoutMembers.bit();
        v.assigned.insert("dave".into(), Vec::from(["Moderator".into()]));
        v.timeouts.insert("dave".into(), 2_000_000_000);
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// Clearing a timeout is a policy commit the same `can_timeout` gate
    /// decides: bob (carrying the bit, strictly senior) may clear dave's,
    /// and a plain member may not.
    #[test]
    fn v2_clear_timeout_needs_can_timeout() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with_timeout_and_bits();
        let next = v2_policy();
        assert!(b.change(&bob, services(), next.clone()).is_ok());
        b.discard(&bob).unwrap();
        assert!(matches!(c.change(&carol, services(), next), Err(Error::NotAllowed(_))));
    }

    /// A role may not carry a bit the author lacks: bob (no `BanMembers`)
    /// cannot create a role with one.
    #[test]
    fn v2_moderator_cannot_author_a_role_with_bits_it_lacks() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().roles.insert(
            "Boss".into(),
            RoleV2 { permissions: Permission::BanMembers.bit(), position: 2 },
        );
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// Editing a role at or above the author's own rank is refused: bob
    /// (top position 1) cannot move the `Moderator` role up to position 0.
    #[test]
    fn v2_moderator_cannot_edit_a_role_at_its_own_rank() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().roles.get_mut("Moderator").unwrap().position = 0;
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// The owner stands above the ladder: alice may create a role carrying
    /// bits no role holds and move the `Moderator` role up.
    #[test]
    fn v2_owner_authors_and_edits_roles() {
        let (alice, mut a, _bob, _b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().roles.insert(
            "Boss".into(),
            RoleV2 { permissions: Permission::IsAdmin.bit(), position: 0 },
        );
        assert!(a.change(&alice, services(), next.clone()).is_ok());
        // `change` leaves its commit pending; clear it before the next one.
        a.discard(&alice).unwrap();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().roles.get_mut("Moderator").unwrap().position = 0;
        assert!(a.change(&alice, services(), next).is_ok());
    }

    /// Changing the `owner` entry is the current owner's only: alice may
    /// pass it to bob, but carol may not.
    #[test]
    fn v2_owner_entry_needs_the_owner() {
        let (alice, mut a, _bob, _b, carol, mut c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().owner = "bob".into();
        assert!(a.change(&alice, services(), next.clone()).is_ok());
        a.discard(&alice).unwrap();
        assert!(matches!(c.change(&carol, services(), next), Err(Error::NotAllowed(_))));
    }

    /// Changing the `everyone` baseline needs `ManageSpaceSettings`: bob
    /// (no such bit) is refused, and carol (holding a role that carries it)
    /// is not.
    #[test]
    fn v2_everyone_needs_manage_space_settings() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with_settings();
        let mut next = v2_settings_policy();
        next.v2.as_mut().unwrap().everyone = Permission::ManageMembers.bit();
        assert!(matches!(b.change(&bob, services(), next.clone()), Err(Error::NotAllowed(_))));
        assert!(c.change(&carol, services(), next).is_ok());
    }

    /// Changing the `may_change_policy` fast path needs
    /// `ManageSpaceSettings`, the same gate as the baseline.
    #[test]
    fn v2_may_change_policy_needs_manage_space_settings() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with_settings();
        let mut next = v2_settings_policy();
        next.v2.as_mut().unwrap().may_change_policy = Vec::from(["Steward".into()]);
        assert!(matches!(b.change(&bob, services(), next.clone()), Err(Error::NotAllowed(_))));
        assert!(c.change(&carol, services(), next).is_ok());
    }

    /// Changing the `services` table (here the history) needs
    /// `ManageSpaceSettings`, the same gate as the baseline.
    #[test]
    fn v2_services_table_needs_manage_space_settings() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with_settings();
        let mut next = v2_settings_policy();
        next.v2.as_mut().unwrap().services.insert(
            NOTES,
            ServiceV2 { history: History::None, ..ServiceV2::default() },
        );
        assert!(matches!(b.change(&bob, services(), next.clone()), Err(Error::NotAllowed(_))));
        assert!(c.change(&carol, services(), next).is_ok());
    }

    /// The `v2_policy` group with a `Steward` role (position 2, below the
    /// ladder) carrying `ManageSpaceSettings`, held by `carol`: her
    /// settings edits pass while bob's (no such bit) do not.
    fn v2_settings_policy() -> Policy {
        let mut base = v2_policy();
        let v = base.v2.as_mut().unwrap();
        v.roles.insert(
            "Steward".into(),
            RoleV2 { permissions: Permission::ManageSpaceSettings.bit(), position: 2 },
        );
        v.assigned.insert("carol".into(), Vec::from(["Steward".into()]));
        base
    }

    fn v2_group_with_settings() -> (Device, Group, Device, Group, Device, Group, Device, Group) {
        v2_group_with(v2_settings_policy())
    }

    /// A moderator may grant a role below their rank: bob (position 1) may
    /// give carol the `Junior` role (position 2, `ManageMembers` only, a
    /// subset of what bob carries).
    #[test]
    fn v2_moderator_grants_a_junior_role() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        let v = next.v2.as_mut().unwrap();
        v.roles.insert(
            "Junior".into(),
            RoleV2 { permissions: Permission::ManageMembers.bit(), position: 2 },
        );
        v.assigned.insert("carol".into(), Vec::from(["Junior".into()]));
        assert!(b.change(&bob, services(), next).is_ok());
    }

    /// A role may not sit above the granter: bob (top position 1) cannot
    /// give dave the `Boss` role at position 0.
    #[test]
    fn v2_moderator_cannot_grant_a_role_above_its_rank() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        let v = next.v2.as_mut().unwrap();
        v.roles.insert(
            "Boss".into(),
            RoleV2 { permissions: Permission::ManageMembers.bit(), position: 0 },
        );
        v.assigned.insert("dave".into(), Vec::from(["Boss".into()]));
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// Reaching sideways is not moderating: bob may not set roles on dave,
    /// who holds the same `Moderator` role.
    #[test]
    fn v2_moderator_cannot_grant_to_a_peer() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        next.v2.as_mut().unwrap().assigned.insert("dave".into(), Vec::from(["Moderator".into()]));
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// A role may not carry a bit the granter lacks: bob has no
    /// `BanMembers`, so granting dave the `Basher` role that carries one is
    /// refused.
    #[test]
    fn v2_moderator_cannot_grant_a_role_with_a_bit_it_lacks() {
        let (_alice, _a, bob, mut b, _carol, _c, _dave, _d) = v2_group();
        let mut next = v2_policy();
        let v = next.v2.as_mut().unwrap();
        v.roles.insert(
            "Basher".into(),
            RoleV2 { permissions: Permission::BanMembers.bit(), position: 2 },
        );
        v.assigned.insert("dave".into(), Vec::from(["Basher".into()]));
        assert!(matches!(b.change(&bob, services(), next), Err(Error::NotAllowed(_))));
    }

    /// Processing a policy commit judges it with the new policy in view:
    /// the `Change` `process` hands to `check` carries the next policy as `next`.
    #[test]
    fn process_shows_the_next_policy_to_check() {
        let (alice, mut a, bob, mut b) = pair();
        let mut next = a.policy().clone();
        next.roles.insert("bob".into(), Role::Admin);
        let c = a.change(&alice, services(), next.clone()).unwrap();
        a.confirm(&alice, &Unverified).unwrap();
        b.discard(&bob).unwrap();
        assert_eq!(b.process(&bob, &c.commit, &Unverified).unwrap(), Incoming::Epoch(2));
        let seen = b.last_change.as_ref().expect("process judged a change");
        assert_eq!(seen.committer, "alice");
        assert_eq!(seen.proposals, vec![("alice".into(), Change1::Extensions)]);
        let n = seen.next.as_ref().expect("the commit carried its next policy");
        assert_eq!(n.role_of("bob"), Role::Admin);
    }

    /// In a v2 group whose `everyone` carries no `SendMessage` bit, carol's
    /// own door (the old rule, default all) still lets her send, but bob's
    /// `process` refuses her message by the `SendMessage` bit and logs the
    /// drop.
    #[test]
    fn process_drops_a_reliable_message_the_v2_policy_forbids_and_logs_it() {
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group();
        let m = c.send(&carol, PRESENCE, b"hi").unwrap();
        assert!(matches!(b.process(&bob, &m, &Unverified), Err(Error::NotAllowed(_))));
        let log = b.audit_log();
        assert_eq!(log.len(), 1);
        assert_eq!(log[0].sender, "carol");
        assert_eq!(log[0].rule, "SendMessage");
        assert_eq!(log[0].epoch, b.epoch());
    }

    /// The same group, but carol holds a role carrying `SendMessage`: bob's
    /// `process` accepts her message and logs nothing.
    #[test]
    fn process_accepts_a_reliable_message_the_v2_policy_allows_without_logging() {
        let mut base = v2_policy();
        let v = base.v2.as_mut().unwrap();
        v.roles.insert("Scribe".into(), RoleV2 { permissions: Permission::SendMessage.bit(), position: 2 });
        v.assigned.insert("carol".into(), Vec::from(["Scribe".into()]));
        let (_alice, _a, bob, mut b, carol, mut c, _dave, _d) = v2_group_with(base);
        let m = c.send(&carol, PRESENCE, b"hi").unwrap();
        assert_eq!(
            b.process(&bob, &m, &Unverified).unwrap(),
            Incoming::Message { service: PRESENCE, sender: "carol".into(), bytes: b"hi".to_vec() }
        );
        assert!(b.audit_log().is_empty());
    }
}
