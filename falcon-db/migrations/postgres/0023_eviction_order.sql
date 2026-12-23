-- PostgreSQL twin of sqlite/0023_eviction_order.sql (adr/0066).
CREATE INDEX idx_chunks_eviction
    ON chunks((CASE WHEN tier = 'event' THEN 1 ELSE 0 END), ended_at, size_bytes)
    WHERE state = 'sealed';
