-- One-time change for tables made before the account column existed.
-- 1. Turn off the old scheduled job first. Once a second user is loaded, the old
--    app would mark that user's rows as gone from the Mac.
-- 2. Set owner to the Mac account name (what `id -un` prints) of the user whose
--    messages are already in the tables, and PROJECT_ID to the project.
-- 3. Run this before the new app. Running it twice is safe.
-- Take a copy of the dataset first if you want a way back.
DECLARE owner STRING DEFAULT 'MAC_ACCOUNT_NAME';
ASSERT owner != 'MAC_ACCOUNT_NAME' AS 'Set owner to the Mac account name first';

ALTER TABLE `PROJECT_ID.message_tables.messages` ADD COLUMN IF NOT EXISTS account STRING;
ALTER TABLE `PROJECT_ID.message_tables.reactions` ADD COLUMN IF NOT EXISTS account STRING;
ALTER TABLE `PROJECT_ID.message_tables.conversations` ADD COLUMN IF NOT EXISTS account STRING;
ALTER TABLE `PROJECT_ID.message_tables.participants` ADD COLUMN IF NOT EXISTS account STRING;
ALTER TABLE `PROJECT_ID.message_tables.attachments` ADD COLUMN IF NOT EXISTS account STRING;

UPDATE `PROJECT_ID.message_tables.messages` SET account = owner WHERE account IS NULL;
UPDATE `PROJECT_ID.message_tables.reactions` SET account = owner WHERE account IS NULL;
UPDATE `PROJECT_ID.message_tables.conversations` SET account = owner WHERE account IS NULL;
UPDATE `PROJECT_ID.message_tables.participants` SET account = owner WHERE account IS NULL;
UPDATE `PROJECT_ID.message_tables.attachments` SET account = owner WHERE account IS NULL;
