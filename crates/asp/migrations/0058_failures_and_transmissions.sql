-- Why a document has failed, as its client reads it (asp::failure), and how often it was transmitted
-- (asp::pipeline::retry_in).
-- failure, fta_failure: a code, a sentence and what the other side has said, sealed; of the document, and of its report
--   to a tax authority. They count while `state` is failed, or `fta_state` failed or rejected. NULL: an older release
--   made it fail.
-- send_no: which transmission of a document of ours. Each has an SBDH id and an ebMS MessageId of its own; the next one
--   begins when the document is sent again after its receiver's access point has refused the last one each time that it
--   went out.
-- send_unanswered: how many times the present one went out, less the signed refusals. NULL: it has not gone out, or
--   nobody counted (an older release). send_refusal: the last refusal that was counted. As in tdd_attempts (0048).
SET LOCAL lock_timeout = '5s';

ALTER TABLE documents
    ADD COLUMN failure bytea,
    ADD COLUMN fta_failure bytea,
    ADD COLUMN send_no integer NOT NULL DEFAULT 0,
    ADD COLUMN send_unanswered integer,
    ADD COLUMN send_refusal uuid;

-- Where a document of ours went before: in an earlier transmission, or to the access point that its receiver has left.
-- Nearly no document has one. sent_at: the AS4 timestamp of the first time that it may have arrived there. confirmed_at:
-- that access point's positive status message came.
CREATE TABLE earlier_transmissions (
    document_id uuid NOT NULL REFERENCES documents (id) ON DELETE CASCADE,
    send_no integer NOT NULL,
    peer_ap text NOT NULL,
    instance_id text NOT NULL,
    sent_at timestamptz,
    confirmed_at timestamptz,
    PRIMARY KEY (document_id, send_no, peer_ap)
);
CREATE INDEX earlier_transmissions_instance ON earlier_transmissions (instance_id);
