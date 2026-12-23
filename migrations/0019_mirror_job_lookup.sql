-- Every pass of the mirror worker looks up the jobs of a version (M7-3).
CREATE INDEX mirror_jobs_version ON mirror_jobs (version_id, host_id);
