-- Why an unfinished publisher operation last stopped, in the words shown to
-- the publisher. A failure can happen between journal steps (a relay query
-- timing out, say), where no checkpoint records it.
ALTER TABLE publisher_operations ADD COLUMN stop_reason TEXT;
