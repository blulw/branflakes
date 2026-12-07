-- 0010: remember each queue item's unshuffled order, so turning shuffle off
-- restores it. While shuffle is off, order_key always equals position.

ALTER TABLE queue_items ADD COLUMN order_key INTEGER NOT NULL DEFAULT 0;
UPDATE queue_items SET order_key = position;
