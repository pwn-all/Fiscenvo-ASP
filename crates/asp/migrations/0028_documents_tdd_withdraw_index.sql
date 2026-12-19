-- no-transaction
-- Look up Withdraw TDDs by their SBDH InstanceIdentifier when corner 5's MLS arrives.
-- Built without blocking writes; if the build fails, see docs/OPERATIONS.md, "Migrations".
CREATE INDEX CONCURRENTLY documents_tdd_withdraw
    ON documents (tdd_withdraw_instance_id) WHERE tdd_withdraw_instance_id IS NOT NULL;
