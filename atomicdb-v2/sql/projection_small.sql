-- The projection's small tables, exported whole (\ir from projection_bulk.sql
-- and projection_delta.sql, inside their transaction).  Together ~0.5M rows,
-- ~1 s on production (30-Nov-2026: backlogitem 454k rows, the rest < 30k).
-- `av2-projection import-delta` empties each table and reloads it, so a row
-- v1 deleted between the bulk and the pause is gone too.  Same queries as
-- export.sql.
\copy (SELECT * FROM atomicdb_campaign ORDER BY id) TO 'campaign.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_campaignvote ORDER BY id) TO 'campaignvote.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_pendingclaim ORDER BY id) TO 'pendingclaim.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_trustedaccount ORDER BY id) TO 'trustedaccount.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_proofcampaign ORDER BY id) TO 'proofcampaign.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_solvetask ORDER BY id) TO 'solvetask.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_workerping ORDER BY id) TO 'workerping.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_contributorpref ORDER BY id) TO 'contributorpref.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_workerserving ORDER BY id) TO 'workerserving.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_openingnamesuggestion ORDER BY id) TO 'openingnamesuggestion.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_openingroute) TO 'openingroute.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_openingnamevote ORDER BY id) TO 'openingnamevote.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_openingnameflag ORDER BY id) TO 'openingnameflag.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_backlogitem ORDER BY id) TO 'backlogitem.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_backlogsubscription ORDER BY id) TO 'backlogsubscription.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_progresssnapshot ORDER BY bucket_start) TO 'progresssnapshot.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_mainlinesnapshot ORDER BY bucket_start) TO 'mainlinesnapshot.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_rootextreme) TO 'rootextreme.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_rootrecord ORDER BY id) TO 'rootrecord.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_watchedkey) TO 'watchedkey.csv' WITH (FORMAT csv, HEADER true)
\copy (SELECT * FROM atomicdb_alicegame ORDER BY id) TO 'alicegame.csv' WITH (FORMAT csv, HEADER true)
