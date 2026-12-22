-- Reply rates by the local hour and weekday you texted, in one-to-one chats.
-- A "send" is one or more texts from you with no answer in between.
-- After 24 hours of silence, another text from you counts as a new send.
-- Hour and weekday are those of the last text in the send.
-- Sends from the latest 7 days are left out, matching reply_rate.sql.
-- Set TIME_ZONE to your own, such as America/New_York.
-- Shows all users together, then each user. "You" is the Mac user whose texts they are.
WITH texts AS (
  SELECT
    m.account,
    m.message_id,
    m.is_from_me,
    m.sent_at,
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
    SUM(IF(is_from_me AND (after_silence OR NOT previous_from_me), 1, 0)) OVER (
      PARTITION BY account, contact ORDER BY sent_at, message_id
      ROWS BETWEEN UNBOUNDED PRECEDING AND CURRENT ROW) AS send_number
  FROM flagged
),
sends AS (
  SELECT
    account,
    contact,
    LOGICAL_OR(is_from_me AND after_silence) AS starts_conversation,
    MAX(IF(is_from_me, sent_at, NULL)) AS last_text_at,
    MIN(IF(is_from_me, NULL, sent_at)) AS reply_at
  FROM numbered
  WHERE send_number > 0
  GROUP BY account, contact, send_number
),
timed AS (
  SELECT
    account,
    starts_conversation,
    EXTRACT(HOUR FROM last_text_at AT TIME ZONE 'TIME_ZONE') AS local_hour,
    EXTRACT(DAYOFWEEK FROM last_text_at AT TIME ZONE 'TIME_ZONE') AS local_day,
    TIMESTAMP_DIFF(reply_at, last_text_at, SECOND) AS reply_seconds
  FROM sends
  JOIN newest USING (account)
  WHERE last_text_at <= TIMESTAMP_SUB(newest_at, INTERVAL 7 DAY)
),
labeled AS (
  SELECT
    account,
    'Time of day' AS split_by,
    CASE
      WHEN local_hour < 6 THEN '1. 12 AM to 6 AM'
      WHEN local_hour < 9 THEN '2. 6 AM to 9 AM'
      WHEN local_hour < 12 THEN '3. 9 AM to 12 PM'
      WHEN local_hour < 15 THEN '4. 12 PM to 3 PM'
      WHEN local_hour < 18 THEN '5. 3 PM to 6 PM'
      WHEN local_hour < 21 THEN '6. 6 PM to 9 PM'
      ELSE '7. 9 PM to 12 AM'
    END AS slot,
    starts_conversation,
    reply_seconds
  FROM timed
  UNION ALL
  SELECT account, 'Hour', FORMAT('%02d:00', local_hour), starts_conversation, reply_seconds
  FROM timed
  UNION ALL
  SELECT
    account,
    'Weekday',
    CASE local_day
      WHEN 2 THEN '1. Monday'
      WHEN 3 THEN '2. Tuesday'
      WHEN 4 THEN '3. Wednesday'
      WHEN 5 THEN '4. Thursday'
      WHEN 6 THEN '5. Friday'
      WHEN 7 THEN '6. Saturday'
      ELSE '7. Sunday'
    END,
    starts_conversation,
    reply_seconds
  FROM timed
)
SELECT
  IFNULL(account, 'All users') AS user,
  split_by,
  slot,
  COUNT(*) AS sends,
  ROUND(100 * COUNTIF(reply_seconds <= 3600) / COUNT(*), 1) AS replied_1h_pct,
  ROUND(100 * COUNTIF(reply_seconds <= 86400) / COUNT(*), 1) AS replied_24h_pct,
  COUNTIF(starts_conversation) AS starters,
  ROUND(100 * SAFE_DIVIDE(COUNTIF(starts_conversation AND reply_seconds <= 3600),
    COUNTIF(starts_conversation)), 1) AS starters_replied_1h_pct,
  ROUND(100 * SAFE_DIVIDE(COUNTIF(starts_conversation AND reply_seconds <= 86400),
    COUNTIF(starts_conversation)), 1) AS starters_replied_24h_pct
FROM labeled
GROUP BY GROUPING SETS ((split_by, slot), (account, split_by, slot))
ORDER BY account IS NOT NULL, account, split_by, slot;
