-- Output files keep their file name, so an app can tell searchable.pdf from text.json.
ALTER TABLE blobs ADD COLUMN name text;
