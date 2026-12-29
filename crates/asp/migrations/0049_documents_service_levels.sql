-- What the service levels of a month are measured from (asp::levels), kept with the document by the statements that
-- change it anyway. NULL in what an older release stored or did: that is not measured.
-- as4_timestamp: when the document was sent, by its sender's clock (AS4 MessageInfo/Timestamp); of a document of ours
--   when it went out for the first time and may have arrived. A repeat does not change it, a new sending by the
--   operator has its own: as4_job is the job that sent it.
-- envelope_bytes: its SBDH envelope, uncompressed; of a document of ours its own size until it is sent. Also how much
--   room it takes in a service that has it in hand (asp::AppState::size_of). Set by whoever stores a document, never
--   filled in later: NULL says that an older release has stored it.
-- receipt_ms: how long our receipt for a received document took, where it was more than Peppol allows.
-- mls_tried_at: when our status message about a received document went out for the first time, by its AS4 timestamp.
-- mls_ended_at: the operator ended that message. It is not required any more (mls_required), but it was.
-- send_tried_at: the first attempt to send a document of ours. delayed_at: its client was told that it has not arrived
--   yet (asp::delay). sendings: both times of each earlier sending with such a delay, where the operator has sent it
--   again.
-- mls_received_at: its receiver's status message came.
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents
    ADD COLUMN as4_timestamp timestamptz,
    ADD COLUMN as4_job bigint,
    ADD COLUMN envelope_bytes integer,
    ADD COLUMN receipt_ms integer,
    ADD COLUMN mls_tried_at timestamptz,
    ADD COLUMN mls_ended_at timestamptz,
    ADD COLUMN send_tried_at timestamptz,
    ADD COLUMN delayed_at timestamptz,
    ADD COLUMN sendings timestamptz[],
    ADD COLUMN mls_received_at timestamptz;
