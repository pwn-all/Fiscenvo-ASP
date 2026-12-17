-- Documents whose FTA report is not confirmed yet, by age: the asp_fta_reports_overdue gauge counts those older
-- than FTA_REPORTING_DEADLINE_HOURS on every metrics scrape.
CREATE INDEX documents_fta_open ON documents (created_at) WHERE fta_state IN ('pending', 'reported');
