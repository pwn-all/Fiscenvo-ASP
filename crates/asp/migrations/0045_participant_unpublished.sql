-- Registered in the SML, and its DNS did not name our SMP for it when it was last asked (asp::sml::check).
SET LOCAL lock_timeout = '5s';

ALTER TABLE participants ADD COLUMN unpublished boolean NOT NULL DEFAULT false;
