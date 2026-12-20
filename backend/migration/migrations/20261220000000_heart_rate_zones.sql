-- Per-user heart-rate zone names and thresholds.
--
-- Both NULL = the built-in defaults (安静 / 通常 / 有酸素 / 高強度 at 80 / 110 / 150).
-- Otherwise exactly four labels (low to high) and the three boundaries between
-- them, strictly increasing: labels[1] < thresholds[1] <= labels[2] < ... .
-- Shape and ranges are validated by api-backend; the CHECK only keeps the two
-- columns in step so a reader never sees half a setting.
ALTER TABLE users
  ADD COLUMN hr_zone_labels TEXT[],
  ADD COLUMN hr_zone_thresholds INTEGER[],
  ADD CONSTRAINT users_hr_zones_shape CHECK (
    (hr_zone_labels IS NULL AND hr_zone_thresholds IS NULL)
    -- IS NOT NULL is required: cardinality(NULL) is NULL, and a CHECK that
    -- evaluates to NULL passes, which would let one column alone be NULL.
    OR (
      hr_zone_labels IS NOT NULL
      AND hr_zone_thresholds IS NOT NULL
      AND cardinality(hr_zone_labels) = 4
      AND cardinality(hr_zone_thresholds) = 3
    )
  );
