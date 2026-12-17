-- Corner 5's signed AS4 receipt for the Tax Data Document (sealed, or a pointer to the object store): the
-- evidence that the report was delivered, and what tells a retried report job it has nothing left to do
-- (corner 5's confirmation may arrive before the receipt is recorded).
ALTER TABLE documents ADD COLUMN tdd_receipt bytea;
-- The PINT AE version a document satisfied (asp::pint::VERSIONS), NULL for refused documents and older rows.
ALTER TABLE documents ADD COLUMN pint_version text;
