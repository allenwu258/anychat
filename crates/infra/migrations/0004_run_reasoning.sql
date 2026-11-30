ALTER TABLE runs ADD COLUMN reasoning TEXT CHECK (
    CASE
        WHEN reasoning IS NULL THEN 1
        WHEN json_valid(reasoning) THEN
            json_type(reasoning) IS 'object'
            AND json_type(reasoning, '$.text') IS 'text'
            AND length(CAST(json_extract(reasoning, '$.text') AS BLOB)) BETWEEN 1 AND 524288
            AND COALESCE(json_extract(reasoning, '$.kind') IN ('thinking', 'summary'), 0)
            AND json_type(reasoning, '$.startedAt') IS 'integer'
            AND json_extract(reasoning, '$.startedAt') >= 0
            AND COALESCE(json_type(reasoning, '$.truncated') IN ('true', 'false'), 0)
            AND (
                json_type(reasoning, '$.endedAt') IS 'null'
                OR (
                    json_type(reasoning, '$.endedAt') IS 'integer'
                    AND json_extract(reasoning, '$.endedAt') >= json_extract(reasoning, '$.startedAt')
                )
            )
            AND (
                json_type(reasoning, '$.answerStartedAt') IS 'null'
                OR (
                    json_type(reasoning, '$.answerStartedAt') IS 'integer'
                    AND json_extract(reasoning, '$.answerStartedAt') >= 0
                )
            )
        ELSE 0
    END
);
