-- How a user wants dates and times of day shown in the web UI: the stored name of a date format
-- (`yyyy-mm-dd`, `d mmm yy`, `mm/dd/yyyy`, `dd/mm/yyyy`) and of a time format (`HH:mm`, `h:mm aa`).
-- NULL is the default, and so is a name this version doesn't know. The store keeps the text and the
-- web channel decides what it means, so a later version can add a format without a migration.
ALTER TABLE users ADD COLUMN date_format TEXT CHECK (date_format <> '');
ALTER TABLE users ADD COLUMN time_format TEXT CHECK (time_format <> '');
