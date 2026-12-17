-- Uniqueness of participants and documents, the access point each document went to, and AS4 duplicate detection
-- per sending access point.

-- Participants: a client's claim on a TIN is 'unverified' until the operator has checked the client owns it
-- (fiscenvo-asp participant-verify); only verified claims are unique, so a squatter's claim blocks nobody.
-- Statuses: unverified -> pending -> registered | failed; deleting -> deleted | delete_failed.
DROP INDEX participants_value;
CREATE UNIQUE INDEX participants_value ON participants (lower(value)) WHERE status NOT IN ('deleted', 'unverified');
CREATE UNIQUE INDEX participants_client_value ON participants (client_id, lower(value)) WHERE status <> 'deleted';

-- One accepted outbound document per invoice UUID and client.
CREATE UNIQUE INDEX documents_outbound_uuid ON documents (client_id, doc_uuid)
    WHERE direction = 'outbound' AND state <> 'rejected';
-- SBDH instance ids: ours are unique; a peer's are unique per peer (two senders may pick the same).
DROP INDEX documents_sbdh;
CREATE UNIQUE INDEX documents_sbdh_outbound ON documents (sbdh_instance_id) WHERE direction = 'outbound';
CREATE UNIQUE INDEX documents_sbdh_inbound ON documents (peer_ap, sbdh_instance_id) WHERE direction = 'inbound';
-- Report-only receivers (MoF predefined endpoints): "delivered" once the FTA has the report.
ALTER TABLE documents ADD COLUMN report_only boolean NOT NULL DEFAULT false;
-- The access point the Tax Data Document went to (corner 5's), recorded before sending; its MLS must come from it.
ALTER TABLE documents ADD COLUMN tdd_peer_ap text;

-- AS4 duplicate detection per sending access point, with a digest of what was signed, linked to what was
-- stored (written in the same transaction as the document).
ALTER TABLE as4_received ADD COLUMN peer_ap text NOT NULL DEFAULT '';
ALTER TABLE as4_received ADD COLUMN refs_sha256 bytea;
ALTER TABLE as4_received DROP CONSTRAINT as4_received_pkey;
ALTER TABLE as4_received ADD PRIMARY KEY (peer_ap, message_id);
CREATE INDEX as4_received_at ON as4_received (received_at);

CREATE INDEX webhook_events_created ON webhook_events (created_at);
