//! Who may do what, as pure vocabulary: the permission names, their bit
//! numbering, and the arithmetic over permission sets. No spaces, no roles,
//! no users — just the `u64` masks the rule functions elsewhere decide
//! against, so both the Idea Chat chat tier and Sigil's named-role group
//! policy run their gates over the same bits.
//!
//! A permission set is a `u64` bitset ([`Permission::bit`] selects a
//! permission's bit); a role's `permissions` field, a space's everyone
//! baseline and a channel's `view` and `post` masks are all of these.
//!
//! ```text
//! ViewChannel     0   ... TimeoutMembers 23    (functional permissions)
//! IsAdmin         63                           (the admin tag, expands to ALL)
//! ```

/// The permission bitset the rules elsewhere decide against: a role's
/// `permissions` field, a space's baseline and a channel's masks are all of
/// these.
pub type PermissionSet = u64;

/// The rank ladder and role rules, run over a read-only [`roles::RoleTable`]
/// view of a permissioned role table.
pub mod roles;

/// One thing a role may allow in a space. A role's set of these is a bitset
/// (`Permission::bit` selects its bit); a member's effective set is the
/// union of the permissions of the roles they hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Permission {
    // ---- messages ----
    /// Read a space channel at all.
    ViewChannel,
    /// Post in a channel.
    SendMessage,
    /// Change one of their own messages.
    EditOwnMessage,
    /// Delete one of their own messages.
    DeleteOwnMessage,
    /// Delete someone else's message.
    DeleteOthersMessage,
    /// Pin and unpin messages.
    ManagePins,
    /// React to messages.
    AddReaction,
    /// Address a message to the whole space.
    MentionEveryone,
    /// Upload an attachment alongside a message.
    AttachFile,
    /// Post a link that the reader expands.
    EmbedLink,
    // ---- voice ----
    /// Join a voice channel's call.
    VoiceConnect,
    /// Unmute their microphone.
    VoiceSpeak,
    /// Use a camera.
    VoiceVideo,
    /// Share a screen.
    VoiceShareScreen,
    /// Mute or deafen someone else for the length of the call.
    VoiceForceMute,
    /// Move someone between calls.
    VoiceMoveMember,
    // ---- channels ----
    /// Create, delete and arrange channels.
    ManageChannels,
    /// Set who may see and post in a channel.
    ManageChannelRoles,
    /// Create and revoke invites.
    ManageInvites,
    // ---- space ----
    /// Create, rename and delete roles.
    ManageRoles,
    /// Remove members from the space.
    ManageMembers,
    /// Ban members so they cannot rejoin until unbanned.
    BanMembers,
    /// Time members out so they cannot send or speak until it expires.
    TimeoutMembers,
    /// Change the space's own settings.
    ManageSpaceSettings,
    /// Every permission. A role with this bit is an admin whatever else it
    /// carries.
    IsAdmin,
}

impl Permission {
    /// Its bit in a permission set.
    pub const fn bit(self) -> u64 {
        1 << match self {
            Permission::ViewChannel => 0,
            Permission::SendMessage => 1,
            Permission::EditOwnMessage => 2,
            Permission::DeleteOwnMessage => 3,
            Permission::DeleteOthersMessage => 4,
            Permission::ManagePins => 5,
            Permission::AddReaction => 6,
            Permission::MentionEveryone => 7,
            Permission::AttachFile => 8,
            Permission::EmbedLink => 9,
            Permission::VoiceConnect => 10,
            Permission::VoiceSpeak => 11,
            Permission::VoiceVideo => 12,
            Permission::VoiceShareScreen => 13,
            Permission::VoiceForceMute => 14,
            Permission::VoiceMoveMember => 15,
            Permission::ManageChannels => 16,
            Permission::ManageChannelRoles => 17,
            Permission::ManageInvites => 18,
            Permission::ManageRoles => 19,
            Permission::ManageMembers => 20,
            Permission::ManageSpaceSettings => 21,
            Permission::BanMembers => 22,
            Permission::TimeoutMembers => 23,
            Permission::IsAdmin => 63,
        }
    }
}

/// Every permission: what the owner holds, and what a role tagged admin
/// expands to.
pub const ALL: u64 = (1u64 << 63) | ((1u64 << 24) - 1);

/// The admin tag alone: what a channel asks of its admins, and what a
/// permission set must cover to count as an admin (for the roster).
pub const ADMIN: u64 = Permission::IsAdmin.bit();

/// The empty mask: what a channel asks of everyone in the space.
pub const EVERYONE: u64 = 0;

/// The default everyone baseline a new space seeds: see, post, own-message
/// edits and deletes, react, attach, embed, and the self-service voice acts.
/// It stops where the acts on other people and on the space begin.
pub const DEFAULT_EVERYONE: u64 =
    Permission::ViewChannel.bit()
    | Permission::SendMessage.bit()
    | Permission::EditOwnMessage.bit()
    | Permission::DeleteOwnMessage.bit()
    | Permission::AddReaction.bit()
    | Permission::AttachFile.bit()
    | Permission::EmbedLink.bit()
    | Permission::VoiceConnect.bit()
    | Permission::VoiceSpeak.bit()
    | Permission::VoiceVideo.bit()
    | Permission::VoiceShareScreen.bit();

/// Expand a permission set: a set carrying the admin tag carries all.
pub fn expand(permissions: PermissionSet) -> PermissionSet {
    if permissions & ADMIN != 0 {
        ALL
    } else {
        permissions
    }
}

/// The union of two permission sets, with the admin tag expanded.
pub fn union(a: PermissionSet, b: PermissionSet) -> PermissionSet {
    expand(a | b)
}

/// Whether a permission set allows `what`. An admin tag allows everything.
pub fn has(permissions: PermissionSet, what: Permission) -> bool {
    covers(permissions, what.bit())
}

/// A set is allowed where it covers every bit of a required mask.
pub fn covers(permissions: PermissionSet, required: PermissionSet) -> bool {
    permissions & required == required
}

#[cfg(test)]
mod tests {
    use super::*;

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

    #[test]
    fn every_permission_has_its_own_bit() {
        let bits = EVERY_PERMISSION.iter().map(|p| p.bit()).collect::<Vec<u64>>();
        assert_eq!(bits.len(), 25, "the enum and the test agree on how many permissions there are");
        for i in 0..bits.len() {
            for j in i + 1..bits.len() {
                assert_eq!(bits[i] & bits[j], 0, "no two permissions share a bit");
            }
        }
    }

    #[test]
    fn the_new_bits_stay_inside_all() {
        assert_eq!(
            Permission::BanMembers.bit() | Permission::TimeoutMembers.bit() | Permission::IsAdmin.bit() | (1u64 << 22) - 1,
            ALL,
            "the ban and timeout bits sit in the space and ALL covers exactly the defined bits",
        );
        for p in [Permission::BanMembers, Permission::TimeoutMembers] {
            assert!((ALL & p.bit()) == p.bit(), "ALL holds every defined bit");
        }
        for unused in 24..63 {
            assert_eq!(ALL & (1u64 << unused), 0, "no invented bit slipped into ALL");
        }
    }

    #[test]
    fn all_covers_exactly_the_defined_bits() {
        let defined = EVERY_PERMISSION.iter().fold(0, |acc, p| acc | p.bit());
        assert_eq!(defined, ALL, "ALL is exactly the union of the defined bits");
    }

    #[test]
    fn expand_of_the_admin_tag_is_every_permission() {
        assert_eq!(expand(Permission::IsAdmin.bit()), ALL, "a set holding only the tag is an admin");
        assert_eq!(expand(Permission::ViewChannel.bit()), Permission::ViewChannel.bit(), "a plain set is unchanged");
    }

    #[test]
    fn the_baseline_is_the_bits_the_docs_list() {
        let docs = [0, 1, 2, 3, 6, 8, 9, 10, 11, 12, 13];
        let mask = docs.iter().fold(0, |acc, b| acc | (1u64 << b));
        assert_eq!(DEFAULT_EVERYONE, mask, "docs/permissions.md's list and the constant agree");
    }
}
