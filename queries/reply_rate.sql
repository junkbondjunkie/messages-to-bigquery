-- Overall reply rate across one-to-one chats.
-- A "send" is one or more texts from you with no answer in between.
-- After 24 hours of silence, another text from you counts as a new send.
-- A reply counts toward the send it follows, timed from the last text in it.
-- Sends from the latest 7 days are left out, so each had 7 days to get a reply.
-- Short codes (banks, passcodes, alerts), group chats and unsent texts are left out.
-- Shows all users together, then each user. "You" is the Mac user whose texts they are.
-- A person who texts two users is counted once for each.
WITH texts AS (
  SELECT
    m.account,
    m.message_id,
    m.is_from_me,
    m.sent_at,
    -- Merges SMS and iMessage chats with the same phone number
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
    LAG(sent_at) OVER (PARTITION BY account, contact ORDER BY sent_at, message_id) AS previous_at
  FROM texts
),
flagged AS (
  SELECT
    *,
    previous_at IS NULL
      OR TIMESTAMP_DIFF(sent_at, previous_at, SECOND) > 86400 AS after_silence
  FROM with_previous
),
numbered AS (
  SELECT
    *,
    SUM(IF(is_from_me AND (after_silence OR NOT previous_from_me), 1, 0))
      OVER (PARTITION BY account, contact ORDER BY sent_at, message_id
            ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS send_number
  FROM flagged
),
tapbacks AS (
  SELECT account, message_id, MIN(reacted_at) AS reacted_at
  FROM `PROJECT_ID.message_tables.reactions`
  WHERE NOT is_from_me AND NOT is_removed
  GROUP BY account, message_id
),
sends AS (
  SELECT
    n.account,
    n.contact,
    n.send_number,
    MAX(IF(n.is_from_me AND n.after_silence, 1, 0)) = 1 AS starts_conversation,
    MAX(IF(n.is_from_me, n.sent_at, NULL)) AS last_text_at,
    MIN(IF(n.is_from_me, NULL, n.sent_at)) AS reply_at,
    MIN(IF(n.is_from_me, t.reacted_at, NULL)) AS tapback_at
  FROM numbered AS n
  LEFT JOIN tapbacks AS t ON t.account = n.account AND t.message_id = n.message_id
  WHERE n.send_number > 0
  GROUP BY n.account, n.contact, n.send_number
),
timed AS (
  SELECT
    account,
    contact,
    starts_conversation,
    TIMESTAMP_DIFF(reply_at, last_text_at, SECOND) AS reply_seconds,
    TIMESTAMP_DIFF(tapback_at, last_text_at, SECOND) AS tapback_seconds
  FROM sends
  JOIN newest USING (account)
  WHERE last_text_at <= TIMESTAMP_SUB(newest_at, INTERVAL 7 DAY)
),
grouped AS (
  SELECT 'All sends' AS measure, * FROM timed
  UNION ALL
  SELECT 'Starting a conversation (after 24h of silence)', * FROM timed WHERE starts_conversation
  UNION ALL
  SELECT 'Mid-conversation', * FROM timed WHERE NOT starts_conversation
)
SELECT
  IFNULL(account, 'All users') AS user,
  measure,
  COUNT(*) AS sends,
  COUNT(DISTINCT CONCAT(account, ' ', contact)) AS people,
  ROUND(100 * COUNTIF(reply_seconds <= 3600) / COUNT(*), 1) AS replied_1h_pct,
  ROUND(100 * COUNTIF(reply_seconds <= 86400) / COUNT(*), 1) AS replied_24h_pct,
  ROUND(100 * COUNTIF(reply_seconds <= 604800) / COUNT(*), 1) AS replied_7d_pct,
  ROUND(100 * COUNTIF(reply_seconds <= 86400 OR tapback_seconds <= 86400) / COUNT(*), 1)
    AS replied_or_tapback_24h_pct,
  ROUND(100 * COUNT(DISTINCT IF(reply_seconds <= 604800, CONCAT(account, ' ', contact), NULL))
    / COUNT(DISTINCT CONCAT(account, ' ', contact)), 1) AS people_who_replied_pct
FROM grouped
GROUP BY GROUPING SETS ((measure), (account, measure))
ORDER BY account IS NOT NULL, account, measure;
