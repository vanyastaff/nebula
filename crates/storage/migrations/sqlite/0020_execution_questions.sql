-- Questions that a waiting node of a run asks a person. The run owns them: a
-- question is inserted by the commit that parks its node, closed at the latest
-- by the commit that ends the run, and purged with it. `body` and `answer` are
-- documents of the engine. What the database reasons about are columns: who may
-- answer, how long, and what became of the question.
CREATE TABLE execution_questions (
    org_id       TEXT    NOT NULL,
    workspace_id TEXT    NOT NULL,
    execution_id TEXT    NOT NULL,
    id           TEXT    NOT NULL,
    node_key     TEXT    NOT NULL,
    body         TEXT    NOT NULL,
    -- Whether only the people in `execution_question_assignees` may answer. A
    -- flag of its own, so that lost rows there cannot open a question to all.
    restricted   INTEGER NOT NULL,
    asked_at     INTEGER NOT NULL,
    expires_at   INTEGER,
    status       TEXT    NOT NULL DEFAULT 'open',
    answer       TEXT,
    -- The person who answered. No foreign key: the record of who decided
    -- outlives the account.
    answered_by  TEXT,
    settled_at   INTEGER,
    CONSTRAINT pk_execution_questions PRIMARY KEY (id),
    CONSTRAINT uq_execution_questions__org_id_workspace_id_id
        UNIQUE (org_id, workspace_id, id),
    CONSTRAINT fk_execution_questions__executions
        FOREIGN KEY (org_id, workspace_id, execution_id)
        REFERENCES executions (org_id, workspace_id, id) ON DELETE CASCADE,
    CONSTRAINT ck_execution_questions__status
        CHECK (status IN ('open', 'answered', 'expired', 'closed')),
    CONSTRAINT ck_execution_questions__settled
        CHECK ((status = 'open') = (settled_at IS NULL)),
    CONSTRAINT ck_execution_questions__answer
        CHECK ((status = 'answered') = (answer IS NOT NULL)
            AND (status = 'answered') = (answered_by IS NOT NULL)),
    CONSTRAINT ck_execution_questions__restricted CHECK (restricted IN (0, 1)),
    CONSTRAINT ck_execution_questions__body_json CHECK (json_valid(body)),
    CONSTRAINT ck_execution_questions__answer_json CHECK (json_valid(answer))
);
-- A node has one open question at most.
CREATE UNIQUE INDEX uq_execution_questions__execution_id_node_key__open
    ON execution_questions (execution_id, node_key) WHERE status = 'open';
-- The list of open questions, newest first.
CREATE INDEX ix_execution_questions__org_id_workspace_id_asked_at_id__open
    ON execution_questions (org_id, workspace_id, asked_at DESC, id DESC)
    WHERE status = 'open';
-- Serves the cascade and the questions of one node.
CREATE INDEX ix_execution_questions__org_id_workspace_id_execution_id
    ON execution_questions (org_id, workspace_id, execution_id);

-- The people a restricted question names: a user id or an e-mail address.
CREATE TABLE execution_question_assignees (
    org_id       TEXT    NOT NULL,
    workspace_id TEXT    NOT NULL,
    question_id  TEXT    NOT NULL,
    assignee     TEXT    NOT NULL,
    CONSTRAINT pk_execution_question_assignees
        PRIMARY KEY (org_id, workspace_id, question_id, assignee),
    CONSTRAINT fk_execution_question_assignees__execution_questions
        FOREIGN KEY (org_id, workspace_id, question_id)
        REFERENCES execution_questions (org_id, workspace_id, id) ON DELETE CASCADE
);

-- Questions take the place of the approval wait, which no action of this
-- server returned and which nothing could answer. A queued command that names
-- one could not be read any more and would hold up every claim that finds it.
DELETE FROM execution_control_queue WHERE json_extract(resume_target, '$.kind') = 'Approval';
DELETE FROM resume_tokens WHERE wait_kind = 'approval';
