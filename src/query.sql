WITH visible AS MATERIALIZED (
    SELECT s.id, s.version, s.step, f.sha256, f.shape, f.scale, f.holes, f.terminal,
           CASE WHEN $4 THEN s.step AND f.shape IS NOT NULL
                ELSE f.sha256 IS NOT NULL END AS ready
    FROM jsonb_to_recordset($2) AS s(id uuid, version uuid, step bool)
    LEFT JOIN search_files f ON f.client_id = $1
        AND (f.id, f.version, f.step) = (s.id, s.version, s.step)
), source AS (
    SELECT * FROM visible WHERE id = $3
), candidates AS (
    SELECT c.id, c.version, coalesce(c.sha256 = q.sha256, false) AS duplicate,
           c.scale / q.scale AS scale, c.holes - q.holes AS holes_delta,
           CASE WHEN c.sha256 = q.sha256 THEN 1.0
                ELSE 1.0 / (1.0 + sqrt(
                     power(c.shape <-> q.shape, 2) +
                     CASE WHEN $5 THEN power(ln(c.scale / q.scale), 2) ELSE 0 END
                )) END AS score
    FROM visible c CROSS JOIN source q
    WHERE c.id <> q.id AND (c.sha256 = q.sha256 OR ($4 AND c.ready AND q.ready))
)
SELECT q.ready, coalesce(q.terminal, false) OR ($4 AND NOT q.step) AS unavailable,
       (SELECT count(*) FROM visible WHERE ready) AS indexed, c.*
FROM source q LEFT JOIN candidates c ON true
ORDER BY c.duplicate DESC, c.score DESC, c.id
LIMIT $6
