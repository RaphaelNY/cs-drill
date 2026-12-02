-- ============================================================
-- 0002_m2_m3_m4.surql
-- namespace: shuati   database: main
-- 版本: 2   （基线 v1 = question + meta + images 桶）
-- 覆盖: M2 刷题 / M3 复习 / M4 套卷 + 同步
-- 原则: 只增不改；全部 IF NOT EXISTS；不触碰既有 question 数据
-- ============================================================

-- ------------------------------------------------------------
-- 同步：设备与游标（本机状态，不参与跨端合并）
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS sync_device SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS device_name  ON sync_device TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS platform     ON sync_device TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS app_version  ON sync_device TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS last_seen_at ON sync_device TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS created_at   ON sync_device TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at   ON sync_device TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_sync_device_last_seen ON sync_device FIELDS last_seen_at;

DEFINE TABLE IF NOT EXISTS sync_cursor SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS device_id      ON sync_cursor TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS resource       ON sync_cursor TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS last_pulled_at ON sync_cursor TYPE option<datetime> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS last_pushed_at ON sync_cursor TYPE option<datetime> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at     ON sync_cursor TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_sync_cursor_device_resource ON sync_cursor FIELDS device_id, resource UNIQUE;

-- ------------------------------------------------------------
-- M4 套卷：试卷元数据 + 有序题目引用（内容表，不参与用户数据同步）
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS exam_paper SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS title          ON exam_paper TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS year           ON exam_paper TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS region         ON exam_paper TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS module         ON exam_paper TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS modules        ON exam_paper TYPE array<string> PERMISSIONS FULL; -- 单模块=[x]；跨模块整卷=[x,y,...]
DEFINE FIELD IF NOT EXISTS origin         ON exam_paper TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS content_hash   ON exam_paper TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS question_count ON exam_paper TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS duration_min   ON exam_paper TYPE option<int> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS questions      ON exam_paper TYPE array<record<question>> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS created_at     ON exam_paper TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at     ON exam_paper TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_exam_paper_hash       ON exam_paper FIELDS content_hash UNIQUE;
DEFINE INDEX IF NOT EXISTS idx_exam_paper_year_region ON exam_paper FIELDS year, region;
DEFINE INDEX IF NOT EXISTS idx_exam_paper_module     ON exam_paper FIELDS module;

-- ------------------------------------------------------------
-- M2 练习会话：一次刷题/套卷/复习的上下文与汇总
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS practice_session SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS mode           ON practice_session TYPE string PERMISSIONS FULL;   -- practice | paper | review
DEFINE FIELD IF NOT EXISTS status         ON practice_session TYPE string PERMISSIONS FULL;   -- active | finished | abandoned
DEFINE FIELD IF NOT EXISTS title          ON practice_session TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS module         ON practice_session TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS paper          ON practice_session TYPE option<record<exam_paper>> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS order_mode     ON practice_session TYPE string PERMISSIONS FULL;   -- sequential | random | weakest | new
DEFINE FIELD IF NOT EXISTS weighted       ON practice_session TYPE bool PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS question_count ON practice_session TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS questions      ON practice_session TYPE array<record<question>> PERMISSIONS FULL; -- 会话题目队列快照，用于断点续刷
DEFINE FIELD IF NOT EXISTS cursor         ON practice_session TYPE int PERMISSIONS FULL; -- 下一题在 questions 中的下标
DEFINE FIELD IF NOT EXISTS answered_count ON practice_session TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS correct_count  ON practice_session TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS started_at     ON practice_session TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS finished_at    ON practice_session TYPE option<datetime> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS elapsed_ms     ON practice_session TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS device_id      ON practice_session TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS created_at     ON practice_session TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at     ON practice_session TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_practice_session_status   ON practice_session FIELDS status, started_at;
DEFINE INDEX IF NOT EXISTS idx_practice_session_module   ON practice_session FIELDS module, started_at;
DEFINE INDEX IF NOT EXISTS idx_practice_session_paper    ON practice_session FIELDS paper;
DEFINE INDEX IF NOT EXISTS idx_practice_session_updated  ON practice_session FIELDS updated_at;

-- ------------------------------------------------------------
-- M2 答题记录：append-only；同步按 updated_at 后写胜出
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS attempt SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS question     ON attempt TYPE record<question> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS session      ON attempt TYPE option<record<practice_session>> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS paper        ON attempt TYPE option<record<exam_paper>> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS mode         ON attempt TYPE string PERMISSIONS FULL;   -- practice | paper | review
DEFINE FIELD IF NOT EXISTS seq          ON attempt TYPE option<int> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS chosen       ON attempt TYPE array<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS correct      ON attempt TYPE bool PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS elapsed_ms   ON attempt TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS review_grade ON attempt TYPE option<string> PERMISSIONS FULL; -- again | hard | good | easy
DEFINE FIELD IF NOT EXISTS answered_at  ON attempt TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS device_id    ON attempt TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS created_at   ON attempt TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at   ON attempt TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_attempt_question_time ON attempt FIELDS question, answered_at;
DEFINE INDEX IF NOT EXISTS idx_attempt_session       ON attempt FIELDS session;
DEFINE INDEX IF NOT EXISTS idx_attempt_paper         ON attempt FIELDS paper;
DEFINE INDEX IF NOT EXISTS idx_attempt_answered_at   ON attempt FIELDS answered_at;
DEFINE INDEX IF NOT EXISTS idx_attempt_updated       ON attempt FIELDS updated_at;

-- ------------------------------------------------------------
-- M3 复习调度：一题一条 SM-2 状态；不物理删除，毕业/挂起用 state 表达
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS review_item SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS question         ON review_item TYPE record<question> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS state            ON review_item TYPE string PERMISSIONS FULL;   -- new | learning | review | graduated | suspended
DEFINE FIELD IF NOT EXISTS ease             ON review_item TYPE float PERMISSIONS FULL;    -- 初始 2.5，下限 1.3
DEFINE FIELD IF NOT EXISTS interval_days    ON review_item TYPE float PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS repetitions      ON review_item TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS lapses           ON review_item TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS due_at           ON review_item TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS last_reviewed_at ON review_item TYPE option<datetime> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS last_result      ON review_item TYPE option<string> PERMISSIONS FULL; -- again | hard | good | easy
DEFINE FIELD IF NOT EXISTS wrong_count      ON review_item TYPE int PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS device_id        ON review_item TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS created_at       ON review_item TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at       ON review_item TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_review_item_question    ON review_item FIELDS question UNIQUE;
DEFINE INDEX IF NOT EXISTS idx_review_item_due         ON review_item FIELDS due_at;
DEFINE INDEX IF NOT EXISTS idx_review_item_state_due   ON review_item FIELDS state, due_at;
DEFINE INDEX IF NOT EXISTS idx_review_item_updated     ON review_item FIELDS updated_at;

-- ------------------------------------------------------------
-- M3 收藏与笔记：一题一条；清空即 content = ''，不做物理删除
-- ------------------------------------------------------------
DEFINE TABLE IF NOT EXISTS note SCHEMAFULL PERMISSIONS NONE;
DEFINE FIELD IF NOT EXISTS question   ON note TYPE record<question> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS favorite   ON note TYPE bool PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS content    ON note TYPE string PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS device_id  ON note TYPE option<string> PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS created_at ON note TYPE datetime PERMISSIONS FULL;
DEFINE FIELD IF NOT EXISTS updated_at ON note TYPE datetime PERMISSIONS FULL;
DEFINE INDEX IF NOT EXISTS idx_note_question ON note FIELDS question UNIQUE;
DEFINE INDEX IF NOT EXISTS idx_note_favorite ON note FIELDS favorite;
DEFINE INDEX IF NOT EXISTS idx_note_updated  ON note FIELDS updated_at;

-- ------------------------------------------------------------
-- 版本记录（补上历史欠账的 meta 版本号）
-- ------------------------------------------------------------
-- 版本号单调递增，重复执行不会降级
UPSERT meta:schema_version SET
  app = 'shuati',
  version = math::max([version ?? 0, 2]),
  updated_at = time::now();
