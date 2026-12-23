-- Migration 0023 — the order a full store gives footage up in (adr/0066).
--
-- Eviction takes every camera's non-event chunks oldest end first, then the
-- event chunks. The leading expression is the query's own, so the feed is an
-- index walk however many old event chunks it must rank last. `size_bytes`
-- makes the index covering for the total of stored footage.
CREATE INDEX idx_chunks_eviction
    ON chunks((CASE WHEN tier = 'event' THEN 1 ELSE 0 END), ended_at, size_bytes)
    WHERE state = 'sealed';
