-- GET /v1/webhook/deliveries: one client's events, newest first.
CREATE INDEX webhook_events_client ON webhook_events (client_id, created_at DESC, id DESC);
