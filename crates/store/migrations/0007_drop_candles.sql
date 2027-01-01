-- Candles are no longer stored: every chart is answered from the data
-- broker (docs/adr/0007). SQLite uses the room they took for new rows; the
-- file does not shrink.

DROP TABLE history_coverage;
DROP TABLE candles;
