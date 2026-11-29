//! Group policy (spec §9): who may change the group, and each service's
//! rules.
//!
//! The policy lives in the group's GroupContext, so every member holds the
//! same one, and so does the server: commits are sent in the clear, which is
//! what lets a server enforce `may_send` and check a checkpoint's trust
//! without reading anything. Members check every commit against the policy
//! of the epoch it applies to ([`Policy::check`]); one that fails never
//! becomes an epoch.
//!
//! Two shapes live here. [`Policy`] is today's role-set tables — every
//! caller, and [`Policy::check`], still speak it. [`PolicyV2`] is the named-role
//! schema of spec §9; its `encode` writes a version-`2` tag, and [`Policy::decode`]
//! reads either tag: a v2 buffer decodes through the bridge constructor
//! [`PolicyV2::from_v2`] back into the role-set shape, so the old gates still
//! judge it until the enforcement rewrite lands.
//!
//! The enforcement split, per permission (SIGIL.md §2): a permission either
//! buys a gate that runs when a commit is checked — on the members' door
//! ([`Policy::check`]) and the server's door (`hub.commit`/`post`/`act`) — or
//! it does not, because the server reads sealed bodies only as headers and a
//! bit that decides by message content can only be enforced by the members'
//! clients, which refuse to compose or apply what their own policy forbids
//! (and, for reliable traffic, log the drop). [`ENFORCED`] and [`UNENFORCED`]
//! hold every [`Permission`] variant exactly once, with the reason; the test
//! `every_permission_is_classified` keeps them exhaustive, so a new bit
//! cannot be added without choosing which side it belongs to.
//!
//! Timeouts on lossy real-time traffic (voice, video, typing) are not
//! decided: nothing here gates them, and they stay an open item (owner
//! decision 2026-11-19).

use std::collections::BTreeMap;

use permissions::{Permission, PermissionSet, ALL, has};
use permissions::roles::RoleTable;

use crate::service::ServiceId;
use crate::wire::{Reader, Writer};
use crate::{Error, Result, UserId};

/// The bits a gate from the enforcement rewrite actually uses, judged on
/// the departing v2 table (SIGIL.md §2 and §3):
/// `SendMessage` (the record-header sender, in `hub.post` and the member
/// drop in `Group::process`), `ManageMembers` (a `Proposal::Add`, and
/// `can_moderate` for a `Proposal::Remove`), `ManageRoles` (the role-table
/// diff: `can_author_role`/`can_edit_role`/`can_grant`/`can_set_roles`),
/// `ManageSpaceSettings` (the `everyone`/`may_change_policy`/`services`
/// diff, the old `may_change_policy` catch-all split), and `BanMembers`
/// with `TimeoutMembers` (the `bans`/`timeouts` diffs, via `can_ban` and
/// `can_timeout`).
pub const ENFORCED: &[Permission] = &[
    Permission::SendMessage,
    Permission::ManageMembers,
    Permission::ManageRoles,
    Permission::ManageSpaceSettings,
    Permission::BanMembers,
    Permission::TimeoutMembers,
];

/// The bits the server cannot gate at a commit, and why. The content bits
/// (`MentionEveryone`, `EmbedLink`, and search, which is not a bit — it
/// moves to the client, SIGIL.md §12) read sealed bodies, so members
/// self-police; the data-record and lossy bits are the members' clients'
/// to enforce (or, for lossy traffic, nobody's yet). The three master
/// deliberately leaves unchecked sit here too.
pub const UNENFORCED: &[(Permission, &str)] = &[
    // The body is sealed: no header bit distinguishes these, so the server
    // cannot even detect a violation (SIGIL.md §2, the "impossible" column).
    (Permission::MentionEveryone, "sealed body; the client refuses to compose without the bit"),
    (Permission::EmbedLink, "sealed body; the client refuses to compose without the bit"),
    // Edits and deletes are sealed data records the members drop (SIGIL.md §6.1);
    // the signed delete Action is gated by the ManageMembers gate, not this bit.
    (Permission::EditOwnMessage, "sealed data record; the members check authorship and their own bit"),
    (Permission::DeleteOwnMessage, "sealed data record; the members check authorship and their own bit"),
    (Permission::DeleteOthersMessage, "the signed Action's author-or-moderator gate reads ManageMembers, not this bit"),
    (Permission::AddReaction, "sealed data record; the members drop a role-forbidden one"),
    (Permission::AttachFile, "the blob reference is sealed; the members drop a role-forbidden one"),
    // Read access is the keying itself (no StateKey for the service means no
    // decryption), not a commit gate that reads this bit (SIGIL.md §2).
    (Permission::ViewChannel, "enforced by keying — no StateKey, no decryption — not a commit gate"),
    // Lossy frames: the server sees only a forgeable leaf index, so a
    // member's client obeys its own bit (SIGIL.md §2, the "N" column).
    (Permission::VoiceConnect, "lossy frame; the client obeys its own bit"),
    (Permission::VoiceSpeak, "lossy frame; the client obeys its own bit"),
    (Permission::VoiceVideo, "lossy frame; the client obeys its own bit"),
    (Permission::VoiceShareScreen, "lossy frame; the client obeys its own bit"),
    (Permission::VoiceForceMute, "master deliberately leaves it unchecked; the bit is carried, nothing gated"),
    (Permission::VoiceMoveMember, "master deliberately leaves it unchecked; the bit is carried, nothing gated"),
    (Permission::ManagePins, "master deliberately leaves it unchecked; the bit is carried, nothing gated"),
    // Server-enforceable in principle, but the structural commit is gated by a
    // sibling bit the ladder reads — this one is the semantic name, not the bit.
    (Permission::ManageChannels, "a service-table change, gated as ManageSpaceSettings on the policy commit"),
    (Permission::ManageChannelRoles, "an overwrite would ride can_set_overwrite; no current door reads this bit yet"),
    (Permission::ManageInvites, "an add, gated as ManageMembers on the Proposal::Add; invite custody is the hub's KeyPackage"),
    // Pure table data: expand() maps a set carrying it to ALL, and the owner
    // holds it; it is the admin tag, not a bit the ladder reads (SIGIL.md §2).
    (Permission::IsAdmin, "the admin tag; expand() maps a set carrying it to ALL, the owner holds it — not a gate bit"),
];

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum Role {
    Member,
    Admin,
    Owner,
}

impl Role {
    fn code(self) -> u8 {
        match self {
            Role::Member => 0,
            Role::Admin => 1,
            Role::Owner => 2,
        }
    }
    fn from_code(c: u8) -> Result<Role> {
        match c {
            0 => Ok(Role::Member),
            1 => Ok(Role::Admin),
            2 => Ok(Role::Owner),
            _ => Err(Error::Malformed("role")),
        }
    }
}

/// A set of roles.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Roles(u8);

impl Roles {
    pub const NONE: Roles = Roles(0);
    pub const ALL: Roles = Roles(0b111);

    pub fn of(roles: &[Role]) -> Roles {
        Roles(roles.iter().fold(0, |m, r| m | 1 << r.code()))
    }
    /// `role` and every role above it.
    pub fn at_least(role: Role) -> Roles {
        Roles::of(&[Role::Member, Role::Admin, Role::Owner].into_iter().filter(|r| *r >= role).collect::<Vec<_>>())
    }
    pub fn contains(self, role: Role) -> bool {
        self.0 & (1 << role.code()) != 0
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum History {
    /// Newcomers read what came before them.
    Full,
    /// Newcomers read from when they joined.
    None,
}

/// When a checkpoint counts as trusted (§7.3).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrustRule {
    /// Distinct people who must agree, the poster included.
    pub people: u8,
    /// Or: any one of these roles agreeing is enough.
    pub or_any_of: Roles,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePolicy {
    pub may_send: Roles,
    // Stateful services only.
    pub history: History,
    /// Seconds between key-update commits; none for no schedule.
    pub rotate_every: Option<u32>,
    /// Records between checkpoints; none for no checkpoints.
    pub checkpoint_every: Option<u32>,
    pub may_checkpoint: Roles,
    pub trust_checkpoint: TrustRule,
}

impl Default for ServicePolicy {
    fn default() -> Self {
        ServicePolicy {
            may_send: Roles::ALL,
            history: History::Full,
            rotate_every: None,
            checkpoint_every: None,
            may_checkpoint: Roles::ALL,
            trust_checkpoint: TrustRule { people: 2, or_any_of: Roles::at_least(Role::Admin) },
        }
    }
}

#[derive(Debug, Clone)]
pub struct Policy {
    /// Everyone not listed is a [`Role::Member`].
    pub roles: BTreeMap<UserId, Role>,
    pub may_add: Roles,
    pub may_remove: Roles,
    pub may_change_policy: Roles,
    pub services: BTreeMap<ServiceId, ServicePolicy>,
    /// The full named-role policy when this one came from a version-2
    /// buffer; `None` for a version-1 policy, which behaves exactly as
    /// before.
    pub v2: Option<PolicyV2>,
}

impl PartialEq for Policy {
    fn eq(&self, other: &Self) -> bool {
        self.roles == other.roles
            && self.may_add == other.may_add
            && self.may_remove == other.may_remove
            && self.may_change_policy == other.may_change_policy
            && self.services == other.services
    }
}
impl Eq for Policy {}

/// What a commit does, as the policy needs to see it.
#[derive(Debug, Clone, Default)]
pub struct Change {
    pub committer: UserId,
    /// Each proposal's author, and what it does.
    pub proposals: Vec<(UserId, Proposal)>,
    /// The policy the commit installs, when one is carried: present on a
    /// commit that changes the group-context extensions (a new policy is
    /// visible there). Judged against this, the departing policy, by the
    /// enforcement ladder.
    pub next: Option<Policy>,
}

impl Change {
    /// The policy this commit installs, if it carries one.
    pub fn next(&self) -> Option<&Policy> {
        self.next.as_ref()
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Proposal {
    Add(UserId),
    /// The user whose leaf is removed.
    Remove(UserId),
    /// The policy or the services table changes.
    Extensions,
}

impl Policy {
    /// A group `owner` made: they own it, admins and up may add and remove,
    /// only the owner may change the policy.
    pub fn new(owner: &str) -> Policy {
        Policy {
            roles: BTreeMap::from([(owner.to_string(), Role::Owner)]),
            may_add: Roles::at_least(Role::Admin),
            may_remove: Roles::at_least(Role::Admin),
            may_change_policy: Roles::of(&[Role::Owner]),
            services: BTreeMap::new(),
            v2: None,
        }
    }

    pub fn role_of(&self, user: &str) -> Role {
        self.roles.get(user).copied().unwrap_or(Role::Member)
    }

    pub fn service(&self, id: ServiceId) -> ServicePolicy {
        self.services.get(&id).cloned().unwrap_or_default()
    }

    /// Whether this policy allows `change`. Leaving is always allowed:
    /// removing one's own leaf needs no role.
    pub fn check(&self, change: &Change) -> Result<()> {
        if let Some(v2) = &self.v2 {
            for (author, p) in &change.proposals {
                self.check_v2(v2, change, author, p)?;
            }
            return Ok(());
        }
        let allowed = |who: &str, roles: Roles| roles.contains(self.role_of(who));
        for (author, p) in &change.proposals {
            let ok = match p {
                Proposal::Add(_) => allowed(author, self.may_add),
                Proposal::Remove(target) => target == author || allowed(author, self.may_remove),
                Proposal::Extensions => allowed(author, self.may_change_policy),
            };
            if !ok {
                return Err(Error::NotAllowed(format!("{author} may not {p:?}")));
            }
        }
        Ok(())
    }

    /// When this policy carries the version-2 table, each proposal is judged
    /// by the named-role ladder instead of the old role-set gates. Judged
    /// against the policy this epoch departs with (`self.v2`), so a commit
    /// cannot act on power a newer policy would grant.
    fn check_v2(&self, v2: &PolicyV2, change: &Change, author: &UserId, p: &Proposal) -> Result<()> {
        let why = match p {
            // Adding someone needs the `ManageMembers` bit; the owner holds
            // it, whoever holds the `Moderator` role does. A user in the
            // departing policy's `bans` is refused outright — a ban never
            // expires and lifts only through a policy commit that removes
            // it.
            Proposal::Add(user) => {
                if v2.bans.contains_key(user) {
                    Some(
                        "That user is banned from the group; only a member senior to them with the Ban Members permission can lift the ban."
                            .to_string(),
                    )
                } else if !permissions::roles::can(v2, author, Permission::ManageMembers) {
                    Some(
                        "Only members with the Manage Members permission may add members."
                            .to_string(),
                    )
                } else {
                    None
                }
            }
            // Removing: leaving is always allowed, or the author may moderate
            // the target (above their rank on the ladder).
            Proposal::Remove(target) => {
                if author == target || permissions::roles::can_moderate(v2, author, target) {
                    None
                } else {
                    Some(
                        "Only members with the Manage Members permission, senior to that member, may remove members."
                            .to_string(),
                    )
                }
            }
            // Policy changes: the commit's new table, when it carries one,
            // is judged rule by rule against this one (the epoch departs
            // with, so power the new table would grant never acts).
            Proposal::Extensions => self.extensions_ok(v2, author, change),
        };
        match why {
            Some(why) => Err(Error::NotAllowed(why)),
            None => Ok(()),
        }
    }

    /// The `Extensions` gate on a v2 table, judged on the departing table.
    /// A changed `owner` is the author's only as the current owner; changes
    /// to `everyone`, `may_change_policy` or the `services` table need
    /// `ManageSpaceSettings` (SIGIL.md §3, the SUSPECTED mapping — the v1
    /// table had one `may_change_policy` catch-all, splitting it is a
    /// choice); and the role-table diff (new role, moved bits, moved
    /// rank, rename, removal) needs `ManageRoles` plus the ladder:
    /// a new role or changed permissions need `can_author_role` (a role
    /// may not carry a bit the author lacks; `IsAdmin` needs `IsAdmin`),
    /// and a changed position, a rename or a removal need `can_edit_role`
    /// (strictly senior to the role, or the owner). The `assigned` diff is
    /// judged per user: a role added to someone needs `can_grant`, and any
    /// change to a user's whole role list needs `can_set_roles` (see
    /// `assigned_ok`).
    fn extensions_ok(&self, v2: &PolicyV2, author: &UserId, change: &Change) -> Option<String> {
        // No new table carried: nothing to diff, and the epoch's table
        // may not change hands silently, so only the owner.
        let Some(next) = change.next().and_then(|n| n.v2.as_ref()).cloned() else {
            return (v2.owner != *author)
                .then(|| "Only the owner may change the group's policy.".to_string());
        };
        // A changed owner is the current owner's only.
        if v2.owner != next.owner && v2.owner != *author {
            return Some("Only the owner may hand the group to someone else.".to_string());
        }
        // `everyone`, `may_change_policy` and the `services` table answer
        // to `ManageSpaceSettings` (SIGIL.md §3, the SUSPECTED mapping —
        // the v1 table had one `may_change_policy` catch-all, splitting it
        // is a choice); the role table answers to `ManageRoles`.
        if (v2.everyone != next.everyone
            || v2.may_change_policy != next.may_change_policy
            || v2.services != next.services)
            && !permissions::roles::can(v2, author, Permission::ManageSpaceSettings)
        {
            return Some(
                "Only members with the Manage Space Settings permission may change the group's settings."
                    .to_string(),
            );
        }
        if v2.roles != next.roles
            && !permissions::roles::can(v2, author, Permission::ManageRoles)
        {
            return Some(
                "Only members with the Manage Roles permission may change the group's roles."
                    .to_string(),
            );
        }
        for (name, new) in &next.roles {
            let ok = match v2.roles.get(name.as_str()) {
                Some(old) if old.permissions == new.permissions
                    && old.position == new.position =>
                {
                    true
                }
                Some(old) => {
                    // Moved bits or rank: each axis that moved must
                    // pass its own gate.
                    (old.permissions == new.permissions
                        || permissions::roles::can_author_role(v2, author, new.permissions))
                        && (old.position == new.position
                            || permissions::roles::can_edit_role(v2, author, name))
                }
                None => {
                    // A role the departing table lacks: fresh, or a
                    // rename (the old name is judged by the removal
                    // arm). A new role sits at the bottom of the
                    // ladder, so only the bits matter.
                    permissions::roles::can_author_role(v2, author, new.permissions)
                }
            };
            if !ok {
                return Some(
                    "Only members with the Manage Roles permission, senior to that role, may change its powers and rank."
                        .to_string(),
                );
            }
        }
        for name in v2.roles.keys() {
            if !next.roles.contains_key(name)
                && !permissions::roles::can_edit_role(v2, author, name)
            {
                return Some(
                    "Only members with the Manage Roles permission, senior to that role, may remove a role."
                        .to_string(),
                );
            }
        }
        self.assigned_ok(v2, author, &next).or_else(|| self.moderations_ok(v2, author, &next))
    }

    /// The `assigned` diff of a policy change. The author's own power is
    /// judged on the departing table — the one both sides already hold, so
    /// it is decidable — but a role this same commit created does not exist
    /// in that table yet, so what a role grants and where it sits is read
    /// from the new table: `AssignView` merges the two. Every role added to
    /// a user answers to `can_grant` (only below the author's rank, and
    /// never carrying a bit the author lacks), and any user whose whole
    /// role list changed answers to `can_set_roles`. The owner is never in
    /// `assigned`, and neither gate can moderate the owner, so ownership is
    /// left to transfer.
    fn assigned_ok(&self, v2: &PolicyV2, author: &UserId, next: &PolicyV2) -> Option<String> {
        for (user, roles) in &next.assigned {
            let old = v2.assigned.get(user).cloned().unwrap_or_default();
            if old == *roles {
                continue;
            }
            let view = AssignView { old: v2, new: next };
            let granted: Vec<&String> = roles.iter().filter(|r| !old.contains(r)).collect();
            if !granted.iter().all(|to| permissions::roles::can_grant(&view, author, user, to)) {
                return Some(
                    "Only members with the Manage Roles permission, senior to that member, may grant that role."
                        .to_string(),
                );
            }
            if !permissions::roles::can_set_roles(&view, author, user, roles) {
                return Some(
                    "Only members with the Manage Roles permission, senior to that member, may change that member's roles."
                        .to_string(),
                );
            }
        }
        None
    }

    /// The `bans` and `timeouts` diffs of a policy change. Adding or
    /// removing a ban answers to `can_ban` — the `BanMembers` bit, strictly
    /// senior to the target, the owner always — and setting or clearing a
    /// timeout answers to `can_timeout`. Both refuse the owner: they are
    /// moved by transfer, never by moderation.
    fn moderations_ok(&self, v2: &PolicyV2, author: &UserId, next: &PolicyV2) -> Option<String> {
        for user in next.bans.keys().chain(v2.bans.keys()) {
            let added_or_lifted = (next.bans.contains_key(user)) != (v2.bans.contains_key(user));
            if added_or_lifted && !permissions::roles::can_ban(v2, author, user) {
                return Some(
                    "Only members with the Ban Members permission, senior to that member, can ban or lift a ban."
                        .to_string(),
                );
            }
        }
        for user in next.timeouts.keys().chain(v2.timeouts.keys()) {
            let set_or_cleared = (next.timeouts.contains_key(user))
                != (v2.timeouts.contains_key(user));
            if set_or_cleared && !permissions::roles::can_timeout(v2, author, user) {
                return Some(
                    "Only members with the Timeout Members permission, senior to that member, can time a member out or lift a timeout."
                        .to_string(),
                );
            }
        }
        None
    }

    pub fn encode(&self) -> Vec<u8> {
        if let Some(v2) = &self.v2 {
            return v2.encode();
        }
        let mut w = Writer::default();
        w.u32(self.roles.len() as u32);
        for (u, r) in &self.roles {
            w.str(u).u8(r.code());
        }
        w.u8(self.may_add.0).u8(self.may_remove.0).u8(self.may_change_policy.0);
        w.u16(self.services.len() as u16);
        for (id, s) in &self.services {
            w.u16(*id).u8(s.may_send.0);
            w.u8(match s.history {
                History::Full => 0,
                History::None => 1,
            });
            w.u32(s.rotate_every.unwrap_or(0)).u32(s.checkpoint_every.unwrap_or(0));
            w.u8(s.may_checkpoint.0).u8(s.trust_checkpoint.people).u8(s.trust_checkpoint.or_any_of.0);
        }
        w.finish()
    }

    /// Read either tag. The old layout (version 1) has no tag byte and its
    /// first byte — a `u32` role count — is never 2, so a leading `2`
    /// distinguishes a version-`2` (spec §9) buffer, which decodes into the
    /// named-role shape and then through the bridge back into this role-set
    /// shape, so `check` keeps behaving as it does today.
    pub fn decode(bytes: &[u8]) -> Result<Policy> {
        if !bytes.is_empty() && bytes[0] == 2 {
            let v2 = PolicyV2::decode(bytes)?;
            return Ok(Policy { v2: Some(v2.clone()), ..v2.from_v2() });
        }
        let mut r = Reader::new(bytes, "policy");
        let roles_mask = |m: u8| if m & !Roles::ALL.0 == 0 { Ok(Roles(m)) } else { Err(Error::Malformed("roles")) };
        let nonzero = |v: u32| (v != 0).then_some(v);
        let mut roles = BTreeMap::new();
        for _ in 0..r.u32()? {
            let u = r.str()?;
            roles.insert(u, Role::from_code(r.u8()?)?);
        }
        let may_add = roles_mask(r.u8()?)?;
        let may_remove = roles_mask(r.u8()?)?;
        let may_change_policy = roles_mask(r.u8()?)?;
        let mut services = BTreeMap::new();
        for _ in 0..r.u16()? {
            let id = r.u16()?;
            let may_send = roles_mask(r.u8()?)?;
            let history = match r.u8()? {
                0 => History::Full,
                1 => History::None,
                _ => return Err(Error::Malformed("history")),
            };
            let s = ServicePolicy {
                may_send,
                history,
                rotate_every: nonzero(r.u32()?),
                checkpoint_every: nonzero(r.u32()?),
                may_checkpoint: roles_mask(r.u8()?)?,
                trust_checkpoint: TrustRule { people: r.u8()?, or_any_of: roles_mask(r.u8()?)? },
            };
            services.insert(id, s);
        }
        r.done()?;
        Ok(Policy { roles, may_add, may_remove, may_change_policy, services, v2: None })
    }
}

// === The version-2 schema (docs/e2ee-protocol.md §9) ===

/// A role's rank position as it goes on the wire: an `i32` biased into a
/// `u32` by 2^31, so a position keeps the same value chat-model carries
/// (its `Role.position` is an `i32`).
type WirePosition = u32;

/// Bias a position into its wire form.
pub fn to_wire(position: i32) -> WirePosition {
    position as u32 ^ 0x8000_0000
}

/// Read a biased position back.
pub fn from_wire(w: WirePosition) -> i32 {
    (w ^ 0x8000_0000) as i32
}

/// A named role: what it grants and where it sits on the ladder (a lower
/// position is more senior, as the `permissions` crate's rules read it).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RoleV2 {
    pub permissions: PermissionSet,
    pub position: i32,
}

/// What a v2 service allows and where it narrows the table per role.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServiceV2 {
    pub history: History,
    pub rotate_every: Option<u32>,
    pub checkpoint_every: Option<u32>,
    /// When a checkpoint counts as trusted: this many people, or any holder
    /// of one of these roles.
    pub trust_people: u8,
    pub trust_or_any_of: Vec<String>,
    /// Per-role overrides of the effective set, `(base | allow) & !deny`,
    /// like a chat channel's overwrites.
    pub overwrites: BTreeMap<String, Overwrite>,
}

impl Default for ServiceV2 {
    fn default() -> Self {
        ServiceV2 {
            history: History::Full,
            rotate_every: None,
            checkpoint_every: None,
            trust_people: 2,
            trust_or_any_of: Vec::from(["Moderator".into()]),
            overwrites: BTreeMap::new(),
        }
    }
}

/// One role's overwrite on a service.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Overwrite {
    pub allow: PermissionSet,
    pub deny: PermissionSet,
}

/// The named-role policy of §9: the owner outside the table, a baseline,
/// named roles on a rank ladder, and who holds which.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PolicyV2 {
    pub owner: UserId,
    /// The baseline every member holds whatever their roles say.
    pub everyone: PermissionSet,
    /// Named roles, by name.
    pub roles: BTreeMap<String, RoleV2>,
    /// Which roles a user holds; absent means none, the bottom of the
    /// ladder. The owner holds everything and is never in here as a target.
    pub assigned: BTreeMap<UserId, Vec<String>>,
    /// Banned users, with the reason they were banned.
    pub bans: BTreeMap<UserId, String>,
    /// Timed-out users, with the unix-seconds expiry. Enforced for stored records
    /// (the hub's `post`) and for a member's own client (`seal`, `send`); timeouts on
    /// lossy real-time traffic (voice, video, typing) are an open decision and
    /// nothing enforces them.
    pub timeouts: BTreeMap<UserId, u64>,
    /// Kept as a fast path: role names whose holders may change this
    /// table; derivable from the roles' permissions.
    pub may_change_policy: Vec<String>,
    pub services: BTreeMap<ServiceId, ServiceV2>,
}

impl PolicyV2 {
    /// A group `owner` made, in the v2 shape: no roles yet, and the
    /// defaults the v1 seeding had — a `Moderator` role (nobody holds it)
    /// carrying the admin-family bits, and the owner alone changing the
    /// policy.
    pub fn new(owner: &str) -> PolicyV2 {
        PolicyV2 {
            owner: owner.to_string(),
            everyone: 0,
            roles: BTreeMap::from([
                ("Moderator".into(), RoleV2 {
                    permissions: Permission::ManageMembers.bit()
                        | Permission::BanMembers.bit()
                        | Permission::TimeoutMembers.bit()
                        | Permission::ManageRoles.bit(),
                    position: 1,
                }),
            ]),
            assigned: BTreeMap::new(),
            bans: BTreeMap::new(),
            timeouts: BTreeMap::new(),
            may_change_policy: Vec::from(["Moderator".into()]),
            services: BTreeMap::new(),
        }
    }

    pub fn service(&self, id: ServiceId) -> ServiceV2 {
        self.services.get(&id).cloned().unwrap_or_default()
    }

    /// Whether every role reference names a role this table has, and whether
    /// the ladder positions are all distinct.
    pub fn well_formed(&self) -> bool {
        self.may_change_policy.iter().all(|r| self.roles.contains_key(r))
            && self.assigned.values().all(|held| held.iter().all(|r| self.roles.contains_key(r)))
            && self.services.values().all(|s|
                s.trust_or_any_of.iter().all(|r| self.roles.contains_key(r))
                    && s.overwrites.keys().all(|r| self.roles.contains_key(r)))
            && positions_distinct(self)
    }

    /// The version-`2` tag, then the §9 layout.
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::default();
        w.u8(2);
        w.str(&self.owner);
        w.u64(self.everyone);
        w.u16(self.roles.len() as u16);
        for (name, r) in &self.roles {
            w.str(name).u64(r.permissions).u32(to_wire(r.position));
        }
        w.u16(self.assigned.len() as u16);
        for (user, held) in &self.assigned {
            w.str(user);
            w.u16(held.len() as u16);
            for role in held {
                w.str(role);
            }
        }
        w.u16(self.bans.len() as u16);
        for (user, reason) in &self.bans {
            w.str(user).str(reason);
        }
        w.u16(self.timeouts.len() as u16);
        for (user, expiry) in &self.timeouts {
            w.str(user).u64(*expiry);
        }
        w.u16(self.may_change_policy.len() as u16);
        for role in &self.may_change_policy {
            w.str(role);
        }
        w.u16(self.services.len() as u16);
        for (id, s) in &self.services {
            w.u16(*id);
            w.u8(match s.history {
                History::Full => 0,
                History::None => 1,
            });
            w.u32(s.rotate_every.unwrap_or(0)).u32(s.checkpoint_every.unwrap_or(0));
            w.u8(s.trust_people);
            w.u16(s.trust_or_any_of.len() as u16);
            for role in &s.trust_or_any_of {
                w.str(role);
            }
            w.u16(s.overwrites.len() as u16);
            for (role, o) in &s.overwrites {
                w.str(role).u64(o.allow).u64(o.deny);
            }
        }
        w.finish()
    }

    /// Read the §9 layout. Role references (in `assigned`, `may_change_policy`,
    /// a service's `or_any_of`/`overwrites`) must name a role this table has,
    /// permission masks must stay inside the vocabulary, and ladder positions
    /// must be distinct: each of those is `Malformed`.
    pub fn decode(bytes: &[u8]) -> Result<PolicyV2> {
        let mut r = Reader::new(bytes, "policy");
        match r.u8()? {
            2 => {}
            _ => return Err(Error::Malformed("policy version")),
        }
        let owner = r.str()?;
        let everyone = r.u64()?;
        let mut roles = BTreeMap::new();
        let mut positions = BTreeMap::new();
        for _ in 0..r.u16()? {
            let name = r.str()?;
            let permissions = r.u64()?;
            let position = from_wire(r.u32()?);
            if permissions & !ALL != 0 {
                return Err(Error::Malformed("role permissions"));
            }
            if positions.insert(position, name.clone()).is_some() {
                return Err(Error::Malformed("position"));
            }
            roles.insert(name, RoleV2 { permissions, position });
        }
        let mut assigned = BTreeMap::new();
        for _ in 0..r.u16()? {
            let user = r.str()?;
            let mut held = Vec::new();
            for _ in 0..r.u16()? {
                let role = r.str()?;
                if !roles.contains_key(&role) {
                    return Err(Error::Malformed("assigned role"));
                }
                held.push(role);
            }
            assigned.insert(user, held);
        }
        let mut bans = BTreeMap::new();
        for _ in 0..r.u16()? {
            let user = r.str()?;
            bans.insert(user, r.str()?);
        }
        let mut timeouts = BTreeMap::new();
        for _ in 0..r.u16()? {
            let user = r.str()?;
            timeouts.insert(user, r.u64()?);
        }
        let mut may_change_policy = Vec::new();
        for _ in 0..r.u16()? {
            let role = r.str()?;
            if !roles.contains_key(&role) {
                return Err(Error::Malformed("may_change_policy role"));
            }
            may_change_policy.push(role);
        }
        let mut services = BTreeMap::new();
        for _ in 0..r.u16()? {
            let id = r.u16()?;
            let history = match r.u8()? {
                0 => History::Full,
                1 => History::None,
                _ => return Err(Error::Malformed("history")),
            };
            let nonzero = |v: u32| (v != 0).then_some(v);
            let rotate_every = nonzero(r.u32()?);
            let checkpoint_every = nonzero(r.u32()?);
            let trust_people = r.u8()?;
            let mut trust_or_any_of = Vec::new();
            for _ in 0..r.u16()? {
                let role = r.str()?;
                if !roles.contains_key(&role) {
                    return Err(Error::Malformed("trust role"));
                }
                trust_or_any_of.push(role);
            }
            let mut overwrites = BTreeMap::new();
            for _ in 0..r.u16()? {
                let role = r.str()?;
                if !roles.contains_key(&role) {
                    return Err(Error::Malformed("overwrite role"));
                }
                let o = Overwrite { allow: r.u64()?, deny: r.u64()? };
                overwrites.insert(role, o);
            }
            services.insert(id, ServiceV2 {
                history,
                rotate_every,
                checkpoint_every,
                trust_people,
                trust_or_any_of,
                overwrites,
            });
        }
        r.done()?;
        Ok(PolicyV2 {
            owner,
            everyone,
            roles,
            assigned,
            bans,
            timeouts,
            may_change_policy,
            services,
        })
    }

    /// The other way: read the named-role tables back as the v1 role-set
    /// shape, so a version-2 buffer still decodes with the old semantics —
    /// the owner is `Owner`, holders of a role with the `ManageMembers` bit
    /// are `Admin`, everyone else is unlisted `Member`. The service rules
    /// stay empty: the v2 service bridge comes with the enforcement rewrite.
    pub fn from_v2(&self) -> Policy {
        let grants_manage = |role: &String| self.roles.get(role).map(|r| has(r.permissions, Permission::ManageMembers)).unwrap_or(false);
        let moderator_adds = self.roles.values().any(|r| has(r.permissions, Permission::ManageMembers));
        let everyone_adds = has(self.everyone, Permission::ManageMembers);
        let mut roles = BTreeMap::new();
        if !self.owner.is_empty() {
            roles.insert(self.owner.clone(), Role::Owner);
        }
        for (user, held) in &self.assigned {
            if held.iter().any(|r| grants_manage(r)) {
                roles.insert(user.clone(), Role::Admin);
            }
        }
        let mut adders = Vec::from([Role::Owner]);
        if moderator_adds {
            adders.push(Role::Admin);
        }
        if everyone_adds {
            adders.push(Role::Member);
        }
        let mut changers = Vec::from([Role::Owner]);
        if self.may_change_policy.iter().any(|r| grants_manage(r)) {
            changers.push(Role::Admin);
        }
        Policy {
            roles,
            may_add: Roles::of(&adders),
            may_remove: Roles::of(&adders),
            may_change_policy: Roles::of(&changers),
            services: BTreeMap::new(),
            v2: None,
        }
    }
}

impl Policy {
    /// Bridge constructor: the role-set tables of the v1 policy as the
    /// named-role tables of §9 — `Owner` becomes the owner field, `Admin`
    /// holders get a `Moderator` role, `Member` is unassigned at the
    /// everyone baseline. The service rules stay in the v1 shape; the
    /// service bridge comes with the enforcement rewrite.
    pub fn to_v2(&self) -> PolicyV2 {
        let owner = self.roles.iter().find(|(_, r)| **r == Role::Owner).map(|(u, _)| u.clone()).unwrap_or(String::new());
        let everyone = self.may_add.contains(Role::Member).then_some(Permission::ManageMembers.bit()).unwrap_or(0);
        PolicyV2 {
            owner,
            everyone,
            roles: BTreeMap::from([
                ("Moderator".into(), RoleV2 {
                    permissions: Permission::ManageMembers.bit() | Permission::ManageRoles.bit(),
                    position: 1,
                }),
            ]),
            assigned: BTreeMap::from_iter(
                self.roles.iter()
                    .filter(|(_, r)| **r == Role::Admin)
                    .map(|(u, _)| (u.clone(), Vec::from(["Moderator".into()])))
            ),
            bans: BTreeMap::new(),
            timeouts: BTreeMap::new(),
            may_change_policy: self.may_change_policy.contains(Role::Admin).then_some(Vec::from(["Moderator".into()])).unwrap_or(Vec::new()),
            services: BTreeMap::new(),
        }
    }
}

/// Whether the ladder positions are all distinct (a total order for `reaches`).
fn positions_distinct(p: &PolicyV2) -> bool {
    let seen = p.roles.values().map(|r| r.position).collect::<Vec<i32>>();
    seen.iter().enumerate().all(|(i, v)| seen[(i + 1)..].iter().all(|w| *w != *v))
}

/// A version-2 group policy is a role table: its owner, its baseline, the
/// roles each member holds, and a role's permissions and position. The
/// rank-ladder and role rules run over this view.
impl permissions::roles::RoleTable for PolicyV2 {
    type Key = String;

    fn owns(&self, user: &String) -> bool {
        user == &self.owner
    }

    fn everyone(&self) -> PermissionSet {
        self.everyone
    }

    fn roles_held(&self, user: &String) -> Option<Vec<String>> {
        self.assigned.get(user).cloned().or(Some(Vec::new()))
    }

    fn role_permissions(&self, role: &String) -> PermissionSet {
        self.roles.get(role).map(|r| r.permissions).unwrap_or(0)
    }

    fn role_position(&self, role: &String) -> Option<i32> {
        self.roles.get(role).map(|r| r.position)
    }
}

/// The view `assigned_ok` judges the ladder against: the departing table's
/// membership (who is here, who the author is, the baseline) with the new
/// table's role definitions, so a role this same commit creates is visible
/// by its permissions and position.
struct AssignView<'a> {
    old: &'a PolicyV2,
    new: &'a PolicyV2,
}

impl RoleTable for AssignView<'_> {
    type Key = String;

    fn owns(&self, user: &String) -> bool {
        self.old.owns(user)
    }

    fn everyone(&self) -> PermissionSet {
        self.old.everyone()
    }

    fn roles_held(&self, user: &String) -> Option<Vec<String>> {
        self.old.roles_held(user)
    }

    fn role_permissions(&self, role: &String) -> PermissionSet {
        self.new.roles.get(role).map(|r| r.permissions).unwrap_or(0)
    }

    fn role_position(&self, role: &String) -> Option<i32> {
        self.new.roles.get(role).map(|r| r.position)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn policy() -> Policy {
        let mut p = Policy::new("owner@id");
        p.roles.insert("admin@id".into(), Role::Admin);
        p.services.insert(1, ServicePolicy { history: History::None, checkpoint_every: Some(500), ..Default::default() });
        p
    }

    fn change(author: &str, p: Proposal) -> Change {
        Change { committer: author.into(), proposals: vec![(author.into(), p)], next: None }
    }

    #[test]
    fn round_trips() {
        assert_eq!(Policy::decode(&policy().encode()).unwrap(), policy());
    }

    #[test]
    fn v1_policy_round_trips() {
        let p = policy();
        let decoded = Policy::decode(&p.encode()).unwrap();
        assert!(decoded.v2.is_none());
        assert_eq!(decoded, p);
        assert_eq!(decoded.encode(), p.encode());
    }

    #[test]
    fn v2_payload_round_trips_byte_for_byte() {
        let mut rich = PolicyV2::new("alice");
        rich.assigned.insert("bob".into(), Vec::from(["Moderator".into()]));
        rich.bans.insert("zed".into(), "troublemaker".into());
        let v2_bytes = rich.encode();
        assert_eq!(v2_bytes[0], 2);

        let p = Policy::decode(&v2_bytes).unwrap();
        // The decoded policy keeps the full v2 table.
        assert_eq!(p.v2.as_ref().unwrap(), &rich);
        // And re-encoding it returns the same buffer, byte for byte.
        assert_eq!(p.encode(), v2_bytes);
        // Decoding again still finds the v2 table.
        let again = Policy::decode(&p.encode()).unwrap();
        assert_eq!(again.v2.as_ref().unwrap(), &rich);
        assert_eq!(again, p);
    }

    #[test]
    fn roles_gate_changes() {
        let p = policy();
        assert!(p.check(&change("admin@id", Proposal::Add("x@id".into()))).is_ok());
        assert!(p.check(&change("member@id", Proposal::Add("x@id".into()))).is_err());
        assert!(p.check(&change("admin@id", Proposal::Remove("member@id".into()))).is_ok());
        assert!(p.check(&change("member@id", Proposal::Remove("admin@id".into()))).is_err());
        assert!(p.check(&change("admin@id", Proposal::Extensions)).is_err());
        assert!(p.check(&change("owner@id", Proposal::Extensions)).is_ok());
    }

    #[test]
    fn anyone_may_leave() {
        assert!(policy().check(&change("member@id", Proposal::Remove("member@id".into()))).is_ok());
    }

    #[test]
    fn every_proposal_is_checked_against_its_author() {
        let p = policy();
        let c = Change {
            committer: "admin@id".into(),
            proposals: vec![(("admin@id".into(), Proposal::Add("x@id".into()))), (("member@id".into(), Proposal::Add("y@id".into())))],
            next: None,
        };
        assert!(p.check(&c).is_err());
    }

    #[test]
    fn wire_positions_round_trip() {
        for p in [i32::MIN, -1, 0, 1, i32::MAX] {
            assert_eq!(from_wire(to_wire(p)), p);
        }
    }

    #[test]
    fn v2_round_trips() {
        // A seeded policy, and one with roles, positions, assignments, bans,
        // timeouts and per-service overwrites.
        let plain = PolicyV2::new("alice");
        assert_eq!(PolicyV2::decode(&plain.encode()).unwrap(), plain);

        let mut rich = PolicyV2::new("alice");
        rich.roles.insert("Mod".into(), RoleV2 { permissions: Permission::ManageMembers.bit() | Permission::ManageRoles.bit(), position: -5 });
        rich.assigned.insert("bob".into(), Vec::from(["Moderator".into(), "Mod".into()]));
        rich.timeouts.insert("bob".into(), 1_700_000_000);
        rich.bans.insert("zed".into(), "troublemaker".into());
        rich.services.insert(1, ServiceV2 {
            history: History::None,
            checkpoint_every: Some(500),
            rotate_every: None,
            trust_people: 3,
            trust_or_any_of: Vec::from(["Moderator".into()]),
            overwrites: BTreeMap::from([("Moderator".into(), Overwrite { allow: Permission::ManageRoles.bit(), deny: Permission::TimeoutMembers.bit() })]),
        });
        assert_eq!(PolicyV2::decode(&rich.encode()).unwrap(), rich);

        // A version-1 policy goes through the bridge and back.
        let v1 = Policy::new("alice");
        assert_eq!(Policy::decode(&v1.to_v2().encode()).unwrap(), v1);
        let v1_rich = Policy {
            roles: BTreeMap::from([("alice".into(), Role::Owner), ("bob".into(), Role::Admin)]),
            may_add: Roles::at_least(Role::Admin),
            may_remove: Roles::at_least(Role::Admin),
            may_change_policy: Roles::of(&[Role::Owner]),
            services: BTreeMap::new(),
            v2: None,
        };
        assert_eq!(Policy::decode(&v1_rich.to_v2().encode()).unwrap(), v1_rich);
    }

    #[test]
    fn decode_refuses_unknown_role_reference() {
        // `assigned` names a role the table does not have.
        let mut bad = PolicyV2::new("alice");
        bad.assigned.insert("bob".into(), Vec::from(["Ghost".into()]));
        assert_eq!(PolicyV2::decode(&bad.encode()).unwrap_err(), Error::Malformed("assigned role"));
    }

    #[test]
    fn decode_refuses_truncated_buffer() {
        let bytes = PolicyV2::new("alice").encode();
        let cut = &bytes[..bytes.len() - 3];
        assert_eq!(PolicyV2::decode(&cut).unwrap_err(), Error::Malformed("policy"));
    }

    /// A three-role ladder: `Top` (most senior, position 0) over `Mid` over
    /// `Low`, an owner above the ladder, and one unassigned member.
    fn ladder() -> PolicyV2 {
        PolicyV2 {
            owner: "owner".into(),
            everyone: 0,
            roles: BTreeMap::from([
                ("Top".into(), RoleV2 { permissions: Permission::ManageMembers.bit(), position: 0 }),
                ("Mid".into(), RoleV2 { permissions: Permission::ManageRoles.bit(), position: 1 }),
                ("Low".into(), RoleV2 { permissions: Permission::BanMembers.bit(), position: 2 }),
            ]),
            assigned: BTreeMap::from([
                ("top".into(), Vec::from(["Top".into()])),
                ("mid".into(), Vec::from(["Mid".into()])),
                ("mid_peer".into(), Vec::from(["Mid".into()])),
                ("low".into(), Vec::from(["Low".into()])),
            ]),
            bans: BTreeMap::new(),
            timeouts: BTreeMap::new(),
            may_change_policy: Vec::new(),
            services: BTreeMap::new(),
        }
    }

    /// Leaving is always allowed by the v2 gates: a member (no roles at all) may be the author of their own removal, and
    /// no one below the ladder may author someone else's. This is tested here and not through `Group::remove`: the MLS
    /// library refuses a member committing their own removal, so the group API has no self-removal path yet.
    #[test]
    fn v2_a_member_may_always_remove_themselves() {
        let p = Policy { v2: Some(PolicyV2::new("alice")), ..Policy::new("alice") };
        assert!(p.check(&change("carol", Proposal::Remove("carol".into()))).is_ok());
        assert!(p.check(&change("carol", Proposal::Remove("dave".into()))).is_err());
    }

    #[test]
    fn v2_timeout_does_not_block_leaving() {
        let mut p = Policy { v2: Some(PolicyV2::new("alice")), ..Policy::new("alice") };
        p.v2.as_mut().unwrap().timeouts.insert("bob".into(), 2_000_000_000);
        assert!(p.check(&change("bob", Proposal::Remove("bob".into()))).is_ok());
    }

    /// The v2 ladder refusals are user-facing sentences, each naming the rule
    /// it failed and who may do the thing — not a bare "may not".
    #[test]
    fn v2_gates_name_the_rule_that_refused() {
        let why = |r: Result<()>| match r {
            Err(Error::NotAllowed(why)) => why,
            other => panic!("expected NotAllowed, got {other:?}"),
        };
        let mut v = ladder();
        v.bans.insert("nobody".into(), "rude".into());
        let pol = |v: PolicyV2| Policy { v2: Some(v), ..Policy::new("owner") };
        let ext = |committer: &str, next: PolicyV2| Change {
            committer: committer.into(),
            proposals: vec![(committer.into(), Proposal::Extensions)],
            next: Some(Policy { v2: Some(next), ..Policy::new("owner") }),
        };

        // A banned user id is refused a re-add, whoever holds the bit.
        assert_eq!(
            why(pol(v.clone()).check(&change("top", Proposal::Add("nobody".into()))).map(|_| ())),
            "That user is banned from the group; only a member senior to them with the Ban Members permission can lift the ban."
        );
        // An unassigned member may not add.
        assert_eq!(
            why(pol(v.clone()).check(&change("nobody", Proposal::Add("fresh".into()))).map(|_| ())),
            "Only members with the Manage Members permission may add members."
        );
        // A member may not remove a peer at their own rank.
        assert_eq!(
            why(pol(v.clone()).check(&change("mid", Proposal::Remove("mid_peer".into()))).map(|_| ())),
            "Only members with the Manage Members permission, senior to that member, may remove members."
        );
        // An epoch whose table is not being handed over: only the owner.
        assert_eq!(
            why(pol(v.clone()).check(&Change { committer: "top".into(), proposals: vec![("top".into(), Proposal::Extensions)], next: None }).map(|_| ())),
            "Only the owner may change the group's policy."
        );
        // A changed owner is the owner's alone.
        {
            let mut n = v.clone();
            n.owner = "bob".into();
            assert_eq!(why(pol(v.clone()).check(&ext("top", n)).map(|_| ())), "Only the owner may hand the group to someone else.");
        }
        // `everyone` answers to ManageSpaceSettings.
        {
            let mut n = v.clone();
            n.everyone = 1;
            assert_eq!(
                why(pol(v.clone()).check(&ext("top", n)).map(|_| ())),
                "Only members with the Manage Space Settings permission may change the group's settings."
            );
        }
        // A role table answers to ManageRoles.
        {
            let mut n = v.clone();
            n.roles.insert("Boss".into(), RoleV2 { permissions: Permission::BanMembers.bit(), position: 3 });
            assert_eq!(
                why(pol(v.clone()).check(&ext("top", n)).map(|_| ())),
                "Only members with the Manage Roles permission may change the group's roles."
            );
        }
        // A role gaining a bit the author lacks: powers-and-rank gate.
        {
            let mut n = v.clone();
            n.roles.get_mut("Top").unwrap().permissions |= Permission::BanMembers.bit();
            assert_eq!(
                why(pol(v.clone()).check(&ext("mid", n)).map(|_| ())),
                "Only members with the Manage Roles permission, senior to that role, may change its powers and rank."
            );
        }
        // Dropping a role at or above the author's own rank: the removal gate.
        {
            let mut n = v.clone();
            n.roles.remove("Top");
            assert_eq!(
                why(pol(v.clone()).check(&ext("mid", n)).map(|_| ())),
                "Only members with the Manage Roles permission, senior to that role, may remove a role."
            );
        }
        // Granting a role: the grant gate.
        {
            let mut n = v.clone();
            n.assigned.insert("nobody".into(), vec!["Top".into()]);
            assert_eq!(
                why(pol(v.clone()).check(&ext("top", n)).map(|_| ())),
                "Only members with the Manage Roles permission, senior to that member, may grant that role."
            );
        }
        // Stripping a member's roles: the set-roles gate.
        {
            let mut n = v.clone();
            n.assigned.insert("mid".into(), Vec::new());
            assert_eq!(
                why(pol(v.clone()).check(&ext("top", n)).map(|_| ())),
                "Only members with the Manage Roles permission, senior to that member, may change that member's roles."
            );
        }
        // Adding a ban: the ban gate.
        {
            let mut n = v.clone();
            n.bans.insert("low".into(), "rude".into());
            assert_eq!(
                why(pol(v.clone()).check(&ext("mid", n)).map(|_| ())),
                "Only members with the Ban Members permission, senior to that member, can ban or lift a ban."
            );
        }
        // Setting a timeout: the timeout gate.
        {
            let mut n = v.clone();
            n.timeouts.insert("low".into(), 2_000_000_000);
            assert_eq!(
                why(pol(v.clone()).check(&ext("mid", n)).map(|_| ())),
                "Only members with the Timeout Members permission, senior to that member, can time a member out or lift a timeout."
            );
        }
    }

    #[test]
    fn v2_ladder_effective() {
        let p = ladder();
        let (owner, top, nobody) = ("owner".to_string(), "top".to_string(), "nobody".to_string());
        // The owner holds everything whatever roles they carry.
        assert_eq!(permissions::roles::effective(&p, &owner), Some(ALL));
        // An assigned user holds their role's bits.
        assert_eq!(permissions::roles::effective(&p, &top), Some(Permission::ManageMembers.bit()));
        // An unassigned member sits at the everyone baseline, not outside the
        // table.
        assert_eq!(permissions::roles::effective(&p, &nobody), Some(0));
    }

    #[test]
    fn v2_ladder_reaches_is_strictly_senior() {
        let p = ladder();
        let top = "top".to_string();
        let mid = "mid".to_string();
        let mid_peer = "mid_peer".to_string();
        let low = "low".to_string();
        let nobody = "nobody".to_string();
        // A role reaches those strictly below it.
        assert!(permissions::roles::reaches(&p, &top, &mid));
        assert!(permissions::roles::reaches(&p, &top, &low));
        assert!(permissions::roles::reaches(&p, &mid, &low));
        // Nobody reaches up the ladder.
        assert!(!permissions::roles::reaches(&p, &low, &mid));
        assert!(!permissions::roles::reaches(&p, &mid, &top));
        assert!(!permissions::roles::reaches(&p, &low, &top));
        // Peers never reach each other.
        assert!(!permissions::roles::reaches(&p, &mid, &mid_peer));
        assert!(!permissions::roles::reaches(&p, &mid_peer, &mid));
        // A member with no roles reaches nobody.
        assert!(!permissions::roles::reaches(&p, &nobody, &low));
    }

    #[test]
    fn v2_ban_never_targets_the_owner() {
        let p = ladder();
        let (top, owner, low) = ("top".to_string(), "owner".to_string(), "low".to_string());
        // No one may ban the owner — ownership is transferred, not revoked.
        assert!(!permissions::roles::can_ban(&p, &top, &owner));
        assert!(!permissions::roles::can_ban(&p, &owner, &owner));
        // The owner may ban a subordinate.
        assert!(permissions::roles::can_ban(&p, &owner, &low));
    }

    #[test]
    fn every_permission_is_classified() {
        const EVERY_PERMISSION: [Permission; 25] = [
            Permission::ViewChannel, Permission::SendMessage, Permission::EditOwnMessage,
            Permission::DeleteOwnMessage, Permission::DeleteOthersMessage, Permission::ManagePins,
            Permission::AddReaction, Permission::MentionEveryone, Permission::AttachFile,
            Permission::EmbedLink, Permission::VoiceConnect, Permission::VoiceSpeak,
            Permission::VoiceVideo, Permission::VoiceShareScreen, Permission::VoiceForceMute,
            Permission::VoiceMoveMember, Permission::ManageChannels, Permission::ManageChannelRoles,
            Permission::ManageInvites, Permission::ManageRoles, Permission::ManageMembers,
            Permission::ManageSpaceSettings, Permission::BanMembers, Permission::TimeoutMembers,
            Permission::IsAdmin,
        ];
        assert_eq!(
            ENFORCED.len() + UNENFORCED.len(),
            EVERY_PERMISSION.len(),
            "the two lists together must hold every permission exactly once"
        );
        for p in EVERY_PERMISSION {
            let enforced = ENFORCED.contains(&p);
            let unenforced = UNENFORCED.iter().any(|(q, _)| *q == p);
            assert!(!(enforced && unenforced), "{p:?} is in both lists");
            assert!(enforced || unenforced, "{p:?} is in neither list — a new bit cannot be added silently");
        }
        // No two bits may share a mask, or a gate would read the wrong one.
        for i in 0..EVERY_PERMISSION.len() {
            for j in (i + 1)..EVERY_PERMISSION.len() {
                assert_eq!(EVERY_PERMISSION[i].bit() & EVERY_PERMISSION[j].bit(), 0);
            }
        }
    }
}
