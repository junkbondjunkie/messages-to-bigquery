-- How long texts wait for an answer in one-to-one chats, across everyone.
-- Several texts in a row from one person count as one, timed from the last of them.
-- 24 hours of silence ends a conversation, so times only cover answers within 24 hours.
-- Texts from the latest 24 hours are left out, so each had a full day to be answered.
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
    IF(previous_at IS NULL
       OR TIMESTAMP_DIFF(sent_at, previous_at, SECOND) > 86400, 1, 0) AS new_conversation
  FROM with_previous
),
numbered AS (
  SELECT
    *,
    SUM(new_conversation) OVER (
      PARTITION BY account, contact ORDER BY sent_at, message_id
      ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS conversation_number,
    SUM(IF(new_conversation = 1 OR is_from_me != previous_from_me, 1, 0)) OVER (
      PARTITION BY account, contact ORDER BY sent_at, message_id
      ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS turn_number
  FROM flagged
),
turns AS (
  SELECT
    account,
    contact,
    conversation_number,
    turn_number,
    is_from_me,
    MIN(sent_at) AS first_text_at,
    MAX(sent_at) AS last_text_at
  FROM numbered
  GROUP BY account, contact, conversation_number, turn_number, is_from_me
),
answered AS (
  SELECT
    account,
    contact,
    is_from_me,
    last_text_at,
    FIRST_VALUE(is_from_me) OVER conversation AS i_started,
    ROW_NUMBER() OVER conversation AS position,
    TIMESTAMP_DIFF(LEAD(first_text_at) OVER conversation, last_text_at, SECOND) / 60 AS minutes
  FROM turns
  WINDOW conversation AS (PARTITION BY account, contact, conversation_number ORDER BY turn_number)
),
complete AS (
  SELECT * FROM answered
  JOIN newest USING (account)
  WHERE last_text_at <= TIMESTAMP_SUB(newest_at, INTERVAL 1 DAY)
),
grouped AS (
  SELECT account, '1. You, in conversations you started' AS measure, minutes
  FROM complete WHERE NOT is_from_me AND i_started
  UNION ALL
  SELECT account, '2. You, answering their first response', minutes
  FROM complete WHERE NOT is_from_me AND i_started AND position = 2
  UNION ALL
  SELECT account, '3. You, answering their later texts', minutes
  FROM complete WHERE NOT is_from_me AND i_started AND position > 2
  UNION ALL
  SELECT account, '4. You, in all conversations', minutes
  FROM complete WHERE NOT is_from_me
  UNION ALL
  SELECT account, '5. Them, answering you in all conversations', minutes
  FROM complete WHERE is_from_me
)
SELECT
  IFNULL(account, 'All users') AS user,
  measure,
  COUNT(*) AS texts_received,
  COUNT(minutes) AS answered_24h,
  ROUND(100 * COUNT(minutes) / COUNT(*), 1) AS answered_24h_pct,
  ROUND(AVG(minutes), 1) AS average_minutes,
  ROUND(APPROX_QUANTILES(minutes, 100)[OFFSET(50)], 1) AS median_minutes,
  ROUND(100 * COUNTIF(minutes <= 5) / COUNT(minutes), 1) AS within_5_min_pct,
  ROUND(100 * COUNTIF(minutes <= 60) / COUNT(minutes), 1) AS within_1h_pct
FROM grouped
GROUP BY GROUPING SETS ((measure), (account, measure))
ORDER BY account IS NOT NULL, account, measure;
