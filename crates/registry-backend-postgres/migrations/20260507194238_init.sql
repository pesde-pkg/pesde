CREATE DOMAIN blake3_hash AS BYTEA CHECK (octet_length(VALUE) = 32);

CREATE TYPE hash_algorithm AS ENUM ('blake3');

CREATE FUNCTION is_valid_digest(algorithm hash_algorithm, digest BYTEA) RETURNS BOOLEAN
	LANGUAGE sql IMMUTABLE
	RETURN coalesce(
		CASE algorithm
			WHEN 'blake3' THEN octet_length(digest) = 32
		END,
		FALSE
	);

CREATE TYPE public_key_algorithm AS ENUM ('mldsa87_p384', 'mldsa44_ed25519');

CREATE TYPE signature_kind AS ENUM ('ssh');

CREATE TYPE version_yank_state AS ENUM ('yanked', 'admin_yanked');

CREATE TYPE tree_kind AS ENUM ('leaf', 'internal');

CREATE TYPE global_op_kind AS ENUM ('scope_genesis');

CREATE TYPE scope_namespace AS ENUM ('signed', 'admin');

CREATE TYPE signed_op_kind AS ENUM (
	'add_member',
	'update_member_grant',
	'rotate_key',
	'remove_member',
	'transfer_ownership',
	'publish_version',
	'set_yanked',
	'set_deprecation'
);

CREATE TYPE admin_op_kind AS ENUM ('transfer_ownership', 'set_yanked');


CREATE TABLE contact (
	id BIGINT GENERATED ALWAYS AS IDENTITY PRIMARY KEY,

	email TEXT NOT NULL DEFAULT '',
	pending_email TEXT NOT NULL DEFAULT '',
	email_token TEXT NOT NULL DEFAULT '',
	signed_at TIMESTAMPTZ
);


CREATE TABLE public_key (
	id blake3_hash PRIMARY KEY,

	algorithm public_key_algorithm NOT NULL,
	data BYTEA NOT NULL,

	contact_id BIGINT,
	locked BOOLEAN NOT NULL DEFAULT FALSE,

	FOREIGN KEY (contact_id) REFERENCES contact (id) ON DELETE SET NULL
);


CREATE TABLE plaintext (
	digest BYTEA NOT NULL,
	algorithm hash_algorithm NOT NULL,
	value TEXT CHECK (value <> ''),

	PRIMARY KEY (digest, algorithm),
	CHECK (is_valid_digest(algorithm, digest))
);


CREATE TABLE global_log (
	id BOOLEAN PRIMARY KEY DEFAULT TRUE CHECK (id)
);


INSERT INTO global_log (id) VALUES (TRUE);


CREATE TABLE global_log_node (
	pos BIGINT PRIMARY KEY,
	blake3 blake3_hash NOT NULL
);


CREATE TABLE global_log_entry (
	idx BIGINT PRIMARY KEY,
	pos BIGINT NOT NULL UNIQUE,

	op_kind global_op_kind NOT NULL,

	published_at TIMESTAMPTZ NOT NULL DEFAULT now(),

	UNIQUE (idx, op_kind),
	FOREIGN KEY (pos) REFERENCES global_log_node (pos)
);


CREATE TABLE global_log_scope_genesis_entry (
	idx BIGINT PRIMARY KEY,

	op_kind global_op_kind NOT NULL DEFAULT 'scope_genesis' CHECK (op_kind = 'scope_genesis'),

	sig_kind signature_kind NOT NULL,
	sig BYTEA NOT NULL,

	name_algorithm hash_algorithm NOT NULL DEFAULT 'blake3' CHECK (name_algorithm = 'blake3'),
	name_blake3 blake3_hash NOT NULL UNIQUE,

	owner_id blake3_hash NOT NULL,
	first_entry_hash blake3_hash NOT NULL,

	UNIQUE (idx, op_kind),
	FOREIGN KEY (idx, op_kind) REFERENCES global_log_entry (idx, op_kind),
	FOREIGN KEY (name_blake3, name_algorithm) REFERENCES plaintext (digest, algorithm),
	FOREIGN KEY (owner_id) REFERENCES public_key (id)
);


CREATE TABLE scope_log_node (
	scope BIGINT NOT NULL,
	pos BIGINT NOT NULL,
	blake3 blake3_hash NOT NULL,

	PRIMARY KEY (scope, pos),
	FOREIGN KEY (scope) REFERENCES global_log_scope_genesis_entry (idx)
);


CREATE TABLE package (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,

	local_name_algorithm hash_algorithm NOT NULL DEFAULT 'blake3' CHECK (local_name_algorithm = 'blake3'),
	local_name_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (scope, idx),
	UNIQUE (scope, local_name_blake3),
	FOREIGN KEY (scope) REFERENCES global_log_scope_genesis_entry (idx),
	FOREIGN KEY (local_name_blake3, local_name_algorithm) REFERENCES plaintext (digest, algorithm)
);


CREATE TABLE package_version (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	package_idx BIGINT NOT NULL,

	version TEXT COLLATE "C" NOT NULL,
	archive_algorithm hash_algorithm NOT NULL,
	archive_digest BYTEA NOT NULL,
	manifest_algorithm hash_algorithm NOT NULL,
	manifest_digest BYTEA NOT NULL,

	PRIMARY KEY (scope, idx),
	UNIQUE (scope, package_idx, version),
	CHECK (is_valid_digest(archive_algorithm, archive_digest)),
	CHECK (is_valid_digest(manifest_algorithm, manifest_digest)),
	FOREIGN KEY (scope) REFERENCES global_log_scope_genesis_entry (idx),
	FOREIGN KEY (scope, package_idx) REFERENCES package (scope, idx)
);


CREATE TABLE member_grant (
	blake3 blake3_hash PRIMARY KEY
);


CREATE TABLE member_grant_package (
	grant_blake3 blake3_hash NOT NULL,
	local_name_algorithm hash_algorithm NOT NULL DEFAULT 'blake3' CHECK (local_name_algorithm = 'blake3'),
	local_name_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (grant_blake3, local_name_blake3),
	FOREIGN KEY (grant_blake3) REFERENCES member_grant (blake3),
	FOREIGN KEY (local_name_blake3, local_name_algorithm) REFERENCES plaintext (digest, algorithm)
);


CREATE TABLE scope_members_node (
	blake3 blake3_hash PRIMARY KEY,
	kind tree_kind NOT NULL,

	UNIQUE (blake3, kind)
);


CREATE TABLE scope_members_leaf_node_entry (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'leaf' CHECK (kind = 'leaf'),
	idx SMALLINT NOT NULL,

	member blake3_hash NOT NULL,
	grant_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES scope_members_node (blake3, kind),
	FOREIGN KEY (member) REFERENCES public_key (id),
	FOREIGN KEY (grant_blake3) REFERENCES member_grant (blake3)
);


CREATE TABLE scope_members_internal_node_key (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'internal' CHECK (kind = 'internal'),
	idx SMALLINT NOT NULL,

	member blake3_hash NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES scope_members_node (blake3, kind),
	FOREIGN KEY (member) REFERENCES public_key (id)
);


CREATE TABLE scope_members_internal_node_child (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'internal' CHECK (kind = 'internal'),
	idx SMALLINT NOT NULL,

	child_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES scope_members_node (blake3, kind),
	FOREIGN KEY (child_blake3) REFERENCES scope_members_node (blake3)
);


CREATE TABLE versions_node (
	blake3 blake3_hash PRIMARY KEY,
	kind tree_kind NOT NULL,

	UNIQUE (blake3, kind)
);


CREATE TABLE versions_leaf_node_entry (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'leaf' CHECK (kind = 'leaf'),
	idx SMALLINT NOT NULL,

	scope BIGINT NOT NULL,
	version_idx BIGINT NOT NULL,
	yank_state version_yank_state,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES versions_node (blake3, kind),
	FOREIGN KEY (scope, version_idx) REFERENCES package_version (scope, idx)
);


CREATE TABLE versions_internal_node_key (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'internal' CHECK (kind = 'internal'),
	idx SMALLINT NOT NULL,

	scope BIGINT NOT NULL,
	version_idx BIGINT NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES versions_node (blake3, kind),
	FOREIGN KEY (scope, version_idx) REFERENCES package_version (scope, idx)
);


CREATE TABLE versions_internal_node_child (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'internal' CHECK (kind = 'internal'),
	idx SMALLINT NOT NULL,

	child_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES versions_node (blake3, kind),
	FOREIGN KEY (child_blake3) REFERENCES versions_node (blake3)
);


CREATE TABLE deprecations_node (
	blake3 blake3_hash PRIMARY KEY,
	kind tree_kind NOT NULL,

	UNIQUE (blake3, kind)
);


CREATE TABLE deprecations_leaf_node_entry (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'leaf' CHECK (kind = 'leaf'),
	idx SMALLINT NOT NULL,

	scope BIGINT NOT NULL,
	package_idx BIGINT NOT NULL,
	reason_algorithm hash_algorithm NOT NULL,
	reason_digest BYTEA NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES deprecations_node (blake3, kind),
	FOREIGN KEY (scope, package_idx) REFERENCES package (scope, idx),
	FOREIGN KEY (reason_digest, reason_algorithm) REFERENCES plaintext (digest, algorithm)
);


CREATE TABLE deprecations_internal_node_key (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'internal' CHECK (kind = 'internal'),
	idx SMALLINT NOT NULL,

	scope BIGINT NOT NULL,
	package_idx BIGINT NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES deprecations_node (blake3, kind),
	FOREIGN KEY (scope, package_idx) REFERENCES package (scope, idx)
);


CREATE TABLE deprecations_internal_node_child (
	node_blake3 blake3_hash NOT NULL,
	kind tree_kind NOT NULL DEFAULT 'internal' CHECK (kind = 'internal'),
	idx SMALLINT NOT NULL,

	child_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (node_blake3, idx),
	FOREIGN KEY (node_blake3, kind) REFERENCES deprecations_node (blake3, kind),
	FOREIGN KEY (child_blake3) REFERENCES deprecations_node (blake3)
);


CREATE TABLE scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	pos BIGINT NOT NULL,

	ns scope_namespace NOT NULL,
	published_at TIMESTAMPTZ NOT NULL DEFAULT now(),

	owner blake3_hash NOT NULL,
	scope_members_root_blake3 blake3_hash NOT NULL,
	versions_root_blake3 blake3_hash NOT NULL,
	deprecations_root_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (scope, idx),
	UNIQUE (scope, idx, ns),
	UNIQUE (scope, pos),
	FOREIGN KEY (scope) REFERENCES global_log_scope_genesis_entry (idx),
	FOREIGN KEY (scope, pos) REFERENCES scope_log_node (scope, pos),
	FOREIGN KEY (owner) REFERENCES public_key (id),
	FOREIGN KEY (scope_members_root_blake3) REFERENCES scope_members_node (blake3),
	FOREIGN KEY (versions_root_blake3) REFERENCES versions_node (blake3),
	FOREIGN KEY (deprecations_root_blake3) REFERENCES deprecations_node (blake3)
);


CREATE TABLE signed_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	ns scope_namespace NOT NULL DEFAULT 'signed' CHECK (ns = 'signed'),
	op_kind signed_op_kind NOT NULL,
	signer blake3_hash NOT NULL,

	sig_kind signature_kind NOT NULL,
	sig BYTEA NOT NULL,

	PRIMARY KEY (scope, idx),
	UNIQUE (scope, idx, op_kind),
	FOREIGN KEY (scope, idx, ns) REFERENCES scope_log_entry (scope, idx, ns),
	FOREIGN KEY (signer) REFERENCES public_key (id)
);


CREATE TABLE signed_add_member_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'add_member' CHECK (op_kind = 'add_member'),

	member blake3_hash NOT NULL,
	grant_blake3 blake3_hash NOT NULL,

	consent_kind signature_kind NOT NULL,
	consent BYTEA NOT NULL,
	nonce BYTEA NOT NULL UNIQUE,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (member) REFERENCES public_key (id),
	FOREIGN KEY (grant_blake3) REFERENCES member_grant (blake3)
);


CREATE TABLE signed_update_member_grant_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'update_member_grant' CHECK (op_kind = 'update_member_grant'),

	member blake3_hash NOT NULL,
	grant_blake3 blake3_hash NOT NULL,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (member) REFERENCES public_key (id),
	FOREIGN KEY (grant_blake3) REFERENCES member_grant (blake3)
);


CREATE TABLE signed_rotate_key_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'rotate_key' CHECK (op_kind = 'rotate_key'),

	new_key blake3_hash NOT NULL,

	consent_kind signature_kind NOT NULL,
	consent BYTEA NOT NULL,
	nonce BYTEA NOT NULL UNIQUE,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (new_key) REFERENCES public_key (id)
);


CREATE TABLE signed_remove_member_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'remove_member' CHECK (op_kind = 'remove_member'),

	member blake3_hash,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (member) REFERENCES public_key (id)
);


CREATE TABLE signed_transfer_ownership_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'transfer_ownership' CHECK (op_kind = 'transfer_ownership'),

	consent_kind signature_kind NOT NULL,
	consent BYTEA NOT NULL,
	nonce BYTEA NOT NULL UNIQUE,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind)
);


CREATE TABLE signed_publish_version_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'publish_version' CHECK (op_kind = 'publish_version'),

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (scope, idx) REFERENCES package_version (scope, idx)
);


CREATE TABLE signed_set_yanked_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'set_yanked' CHECK (op_kind = 'set_yanked'),

	version_idx BIGINT NOT NULL,
	yanked BOOLEAN NOT NULL,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (scope, version_idx) REFERENCES package_version (scope, idx)
);


CREATE TABLE signed_set_deprecation_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind signed_op_kind NOT NULL DEFAULT 'set_deprecation' CHECK (op_kind = 'set_deprecation'),

	package_idx BIGINT NOT NULL,
	reason_algorithm hash_algorithm,
	reason_digest BYTEA,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES signed_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (scope, package_idx) REFERENCES package (scope, idx),
	FOREIGN KEY (reason_digest, reason_algorithm) REFERENCES plaintext (digest, algorithm) MATCH FULL
);


CREATE TABLE admin_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	ns scope_namespace NOT NULL DEFAULT 'admin' CHECK (ns = 'admin'),
	op_kind admin_op_kind NOT NULL,

	PRIMARY KEY (scope, idx),
	UNIQUE (scope, idx, op_kind),
	FOREIGN KEY (scope, idx, ns) REFERENCES scope_log_entry (scope, idx, ns)
);


CREATE TABLE admin_transfer_ownership_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind admin_op_kind NOT NULL DEFAULT 'transfer_ownership' CHECK (op_kind = 'transfer_ownership'),

	new_owner blake3_hash NOT NULL,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES admin_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (new_owner) REFERENCES public_key (id)
);


CREATE TABLE admin_set_yanked_scope_log_entry (
	scope BIGINT NOT NULL,
	idx BIGINT NOT NULL,
	op_kind admin_op_kind NOT NULL DEFAULT 'set_yanked' CHECK (op_kind = 'set_yanked'),

	version_idx BIGINT NOT NULL,
	yanked BOOLEAN NOT NULL,

	PRIMARY KEY (scope, idx),
	FOREIGN KEY (scope, idx, op_kind) REFERENCES admin_scope_log_entry (scope, idx, op_kind),
	FOREIGN KEY (scope, version_idx) REFERENCES package_version (scope, idx)
);


CREATE TABLE scope_label (
	scope BIGINT NOT NULL,
	public_key_id blake3_hash NOT NULL,

	label TEXT NOT NULL,
	signed_at TIMESTAMPTZ NOT NULL,

	PRIMARY KEY (scope, public_key_id),
	FOREIGN KEY (scope) REFERENCES global_log_scope_genesis_entry (idx) ON DELETE CASCADE,
	FOREIGN KEY (public_key_id) REFERENCES public_key (id) ON DELETE CASCADE
);
