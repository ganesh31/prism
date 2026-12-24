-- When history was last read, so today's stored daily candle can be told
-- from newer minutes built from ticks. NULL for rows from before this.

ALTER TABLE history_coverage ADD COLUMN checked_time INTEGER;  -- UTC ms
