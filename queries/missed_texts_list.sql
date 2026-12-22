-- The list of missed texts, newest first, from people you have texted before.
-- Missed means no text or tapback from you within 7 days.
-- To see only ones with a question mark, add: AND asks_question
-- Several texts in a row from one person count as one, timed from the last of them.
-- Texts from the latest 7 days are left out, so each had a full week to be answered.
-- Short codes (banks, passcodes, alerts), group chats and unsent texts are left out.
-- "You" is the Mac user named in the first column.
-- Set TIME_ZONE to your own, such as America/New_York.
WITH texts AS (
  SELECT
    m.account,
    m.message_id,
    m.is_from_me,
    m.sent_at,
    m.text,
    m.sender_name,
    IF(c.identifier LIKE '%@%', LOWER(c.identifier),
       RIGHT(REGEXP_REPLACE(c.identifier, r'[^0-9]', ''), 10)) AS contact
  FROM `PROJECT_ID.message_tables.messages` AS m
  JOIN `PROJECT_ID.message_tables.conversations` AS c
    ON c.account = m.account AND c.conversation_id = m.conversation_id
  WHERE NOT c.is_group
    AND m.sent_at IS NOT NULL
    AND m.kind NOT IN ('group_change', 'unsent', 'audio_kept')
    AND (c.identifier LIKE '%@%'
         OR LENGTH(REGEXP_REPLACE(c.identifier, r'[^0-9]', '')) >= 10)
),
-- Each user's own latest text, because one user's sync can fall behind another's
newest AS (
  SELECT account, MAX(sent_at) AS newest_at FROM texts GROUP BY account
),
with_previous AS (
  SELECT
    *,
    LAG(is_from_me) OVER (PARTITION BY account, contact ORDER BY sent_at, message_id) AS previous_from_me,
    LAG(sent_at) OVER (PARTITION BY account, contact ORDER BY sent_at, message_id) AS previous_at,
    MIN(IF(is_from_me, sent_at, NULL)) OVER (
      PARTITION BY account, contact ORDER BY sent_at, message_id
      ROWS BETWEEN 1 FOLLOWING AND UNBOUNDED FOLLOWING) AS my_next_text_at,
    LOGICAL_OR(is_from_me) OVER (PARTITION BY account, contact) AS i_have_texted_them
  FROM texts
),
numbered AS (
  SELECT
    *,
    SUM(IF(previous_at IS NULL
           OR is_from_me != previous_from_me
           OR TIMESTAMP_DIFF(sent_at, previous_at, SECOND) > 86400, 1, 0)) OVER (
      PARTITION BY account, contact ORDER BY sent_at, message_id
      ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS turn_number
  FROM with_previous
),
my_tapbacks AS (
  SELECT account, message_id, MIN(reacted_at) AS reacted_at
  FROM `PROJECT_ID.message_tables.reactions`
  WHERE is_from_me AND NOT is_removed
  GROUP BY account, message_id
),
incoming AS (
  SELECT
    n.account,
    n.contact,
    n.i_have_texted_them,
    MAX(n.sent_at) AS last_text_at,
    MIN(n.my_next_text_at) AS my_next_text_at,
    MIN(t.reacted_at) AS tapback_at,
    MAX(n.sender_name) AS sender_name,
    STRING_AGG(n.text, ' / ' ORDER BY n.sent_at, n.message_id) AS their_text,
    LOGICAL_OR(IFNULL(STRPOS(REGEXP_REPLACE(n.text, r'https?://\S+', ''), '?') > 0, FALSE)) AS asks_question
  FROM numbered AS n
  LEFT JOIN my_tapbacks AS t ON t.account = n.account AND t.message_id = n.message_id
  WHERE NOT n.is_from_me
  GROUP BY n.account, n.contact, n.i_have_texted_them, n.turn_number
),
judged AS (
  SELECT
    *,
    IFNULL(my_next_text_at <= TIMESTAMP_ADD(last_text_at, INTERVAL 7 DAY), FALSE) AS texted_back,
    IFNULL(tapback_at <= TIMESTAMP_ADD(last_text_at, INTERVAL 7 DAY), FALSE) AS tapped_back
  FROM incoming
  JOIN newest USING (account)
  WHERE last_text_at <= TIMESTAMP_SUB(newest_at, INTERVAL 7 DAY)
)
SELECT
  account AS user,
  DATETIME(last_text_at, 'TIME_ZONE') AS sent_local_time,
  contact,
  sender_name,
  asks_question,
  their_text
FROM judged
WHERE i_have_texted_them
  AND NOT texted_back
  AND NOT tapped_back
ORDER BY last_text_at DESC;
