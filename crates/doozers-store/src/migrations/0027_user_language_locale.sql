-- The language a user wants agents to reply in and the locale whose number, currency, and unit
-- conventions they want, both as BCP 47 tags (`fr`, `pt-BR`, `en-US`). NULL is not set. The store
-- keeps the text and the web channel checks it is well formed, so a form can't store anything else.
ALTER TABLE users ADD COLUMN language TEXT CHECK (language <> '');
ALTER TABLE users ADD COLUMN locale TEXT CHECK (locale <> '');
