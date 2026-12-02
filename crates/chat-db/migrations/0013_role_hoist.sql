-- Display separately ("hoist"): a role with this set gets its own section in the member list, ordered by the role's position,
-- and its online holders are listed there instead of under plain Online. Off for everything that exists, except the seeded
-- Admin and Moderator, which staff expect to see grouped (matched by name, like the 0006 colours and 0007 mentions).
ALTER TABLE space_roles ADD COLUMN hoist boolean NOT NULL DEFAULT false;
UPDATE space_roles SET hoist = true WHERE name IN ('Admin', 'Moderator');
