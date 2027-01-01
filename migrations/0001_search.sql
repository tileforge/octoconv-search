CREATE EXTENSION IF NOT EXISTS vector;

CREATE TABLE search_files (
    client_id uuid NOT NULL,
    id uuid NOT NULL,
    version uuid NOT NULL,
    step boolean NOT NULL,
    sha256 text CHECK (sha256 ~ '^[0-9a-f]{64}$'),
    shape vector(12),
    scale double precision,
    holes integer,
    job_id uuid,
    retry_at timestamptz NOT NULL DEFAULT now(),
    terminal boolean NOT NULL DEFAULT false,
    lease uuid,
    lease_until timestamptz,
    claimed_cad boolean NOT NULL DEFAULT false,
    PRIMARY KEY (client_id, id),
    CHECK ((lease IS NULL) = (lease_until IS NULL)),
    CHECK (step OR (shape IS NULL AND job_id IS NULL)),
    CHECK ((shape IS NULL) = (scale IS NULL) AND (shape IS NULL) = (holes IS NULL))
);
