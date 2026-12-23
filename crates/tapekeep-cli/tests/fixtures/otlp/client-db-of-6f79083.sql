BEGIN TRANSACTION;
CREATE TABLE import_memory (
                 session_uid TEXT NOT NULL,
                 key         TEXT NOT NULL,
                 place       INTEGER NOT NULL,
                 value       TEXT NOT NULL,
                 PRIMARY KEY (session_uid, key, place)
             ) WITHOUT ROWID;
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','call-id:call_0',1,'2027-01-15T08:00:01.500000000Z evt_1853bfef8d6920f80414261ac259b7ee');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','call-id:call_0',2,'2027-01-15T08:00:02.500000000Z evt_a4f308f470d8062c35d386b6dca10f38');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','call-id:call_0',3,'2027-01-15T08:00:03.500000000Z evt_900d13004ad3afdd53e44d5cee41b9d8');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','call:call_0',1,'{"told_by":[[{"trace":"span1","span":"0000000000000001","parent":"","kind":"Model","start":1800000001000000000,"end":1800000001500000000},1]],"said_before":0,"content":"8434380aa5d41e754df454b3"}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','call:call_0',2,'{"told_by":[[{"trace":"span2","span":"0000000000000002","parent":"","kind":"Model","start":1800000002000000000,"end":1800000002500000000},1]],"said_before":0,"content":""}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','call:call_0',3,'{"told_by":[[{"trace":"span3","span":"0000000000000003","parent":"","kind":"Model","start":1800000003000000000,"end":1800000003500000000},1]],"said_before":0,"content":"8434380aa5d41e754df454b3"}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','result:call_0',1,'{"told_by":[[{"trace":"span2","span":"0000000000000002","parent":"","kind":"Model","start":1800000002000000000,"end":1800000002500000000},1]],"said_before":0,"content":"729daf8abadeeddc946a3478"}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','result:call_0',2,'{"told_by":[[{"trace":"span3","span":"0000000000000003","parent":"","kind":"Model","start":1800000003000000000,"end":1800000003500000000},1]],"said_before":0,"content":"ae391d3e4b9f219c95df8bde"}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','result:call_0',3,'{"told_by":[[{"trace":"span4","span":"0000000000000004","parent":"","kind":"Model","start":1800000004000000000,"end":1800000004500000000},1]],"said_before":0,"content":"729daf8abadeeddc946a3478"}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','text:a5394e62c432fbb6e13161d5',1,'{"told_by":[[{"trace":"span4","span":"0000000000000004","parent":"","kind":"Model","start":1800000004000000000,"end":1800000004500000000},1]],"said_before":0,"content":""}');
INSERT INTO "import_memory" VALUES('ses_807802bb9b09d65e6d7843b6aa15f620','text:d7e7ccda8bd235bdc3b499a7',1,'{"told_by":[[{"trace":"span1","span":"0000000000000001","parent":"","kind":"Model","start":1800000001000000000,"end":1800000001500000000},1]],"said_before":0,"content":""}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','call-id:c0',1,'2027-01-15T08:00:17.000000000Z evt_ede802f3fb000d983e399734eff8c546');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','call-id:c1',1,'2027-01-15T08:00:35.000000000Z evt_1984c3ee6c6ecb3d8771646479003631');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','call:c0',1,'{"told_by":[[{"trace":"t1","span":"s1","parent":"","kind":"Event","start":1800000017000000000,"end":1800000017000000000},1]],"said_before":0,"content":"8434380aa5d41e754df454b3"}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','call:c1',1,'{"told_by":[[{"trace":"t1","span":"s3","parent":"","kind":"Event","start":1800000035000000000,"end":1800000035000000000},1]],"said_before":0,"content":"8434380aa5d41e754df454b3"}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','result:c0',1,'{"told_by":[[{"trace":"t1","span":"s2","parent":"","kind":"Event","start":1800000018000040000,"end":1800000018000040000},1]],"said_before":0,"content":"ae391d3e4b9f219c95df8bde"}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','result:c1',1,'{"told_by":[[{"trace":"t1","span":"s4","parent":"","kind":"Event","start":1800000036000120000,"end":1800000036000120000},1]],"said_before":0,"content":"ae391d3e4b9f219c95df8bde"}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','text:4591b564480051be2282f9e1',1,'{"told_by":[[{"trace":"t1","span":"s3","parent":"","kind":"Event","start":1800000027000080000,"end":1800000027000080000},1]],"said_before":0,"content":""}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','text:a5394e62c432fbb6e13161d5',1,'{"told_by":[[{"trace":"t1","span":"s2","parent":"","kind":"Event","start":1800000026000000000,"end":1800000026000000000},1]],"said_before":0,"content":""}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','text:a5394e62c432fbb6e13161d5',2,'{"told_by":[[{"trace":"t1","span":"s4","parent":"","kind":"Event","start":1800000044000000000,"end":1800000044000000000},1]],"said_before":0,"content":""}');
INSERT INTO "import_memory" VALUES('ses_c5dd3f25e8296d049b6664db3f9dae4e','text:d7e7ccda8bd235bdc3b499a7',1,'{"told_by":[[{"trace":"t1","span":"s1","parent":"","kind":"Event","start":1800000009000000000,"end":1800000009000000000},1]],"said_before":0,"content":""}');
CREATE TABLE imported_events (
                 event TEXT PRIMARY KEY
             ) WITHOUT ROWID;
INSERT INTO "imported_events" VALUES('003808bde8c6b165a3705fdda3a8af3e');
INSERT INTO "imported_events" VALUES('116724382891f2c221519f4cdce0ad94');
INSERT INTO "imported_events" VALUES('1c057684392e18d06d9c4022b34e4074');
INSERT INTO "imported_events" VALUES('21be7eb9956473cb575429d58948f2c0');
INSERT INTO "imported_events" VALUES('867ccf49c007a0e4d3bc71046fc42972');
INSERT INTO "imported_events" VALUES('8f8c7fef8dbd0a26b2de3c24f53dc652');
INSERT INTO "imported_events" VALUES('9b4e1c42111098b93147c4efb51942c4');
INSERT INTO "imported_events" VALUES('9bc407bbb0f714c983ac023f884b34c8');
INSERT INTO "imported_events" VALUES('9f8b1ccc884a634a054c40dfe998ea56');
INSERT INTO "imported_events" VALUES('a0b164d544039329a78e9f8b359c3091');
INSERT INTO "imported_events" VALUES('a2a943c3d4202be07711ed77377646b7');
INSERT INTO "imported_events" VALUES('be2e90553ae4072ef16e9db516b83fff');
INSERT INTO "imported_events" VALUES('c55b543d6656348b1b6f8bfe7930b3ac');
INSERT INTO "imported_events" VALUES('c8b43ae9e158987127b2adf47f234603');
INSERT INTO "imported_events" VALUES('cd0d2b1197eb151816204d27921e5aa0');
INSERT INTO "imported_events" VALUES('d3a30816aa9ec26e98404bb4535bd652');
INSERT INTO "imported_events" VALUES('ed498c14ee8292e34441bbceb3bfc30a');
INSERT INTO "imported_events" VALUES('ef79b6e98ed5f6ab68b47220f4b009e7');
INSERT INTO "imported_events" VALUES('fabf28353bf316580e84d13541cb34c7');
INSERT INTO "imported_events" VALUES('fd07303ac7a78d0f83567bc708fe63a0');
CREATE TABLE notes (
                 name  TEXT PRIMARY KEY,
                 value TEXT NOT NULL
             );
CREATE TABLE source_checkpoints (
                 source_id       TEXT PRIMARY KEY,
                 harness         TEXT NOT NULL,
                 path            TEXT NOT NULL,
                 dev_id          INTEGER NOT NULL,
                 inode           INTEGER NOT NULL,
                 header_blake3   TEXT NOT NULL,
                 byte_offset     INTEGER NOT NULL,
                 line_num        INTEGER NOT NULL,
                 last_rowid      INTEGER NOT NULL,
                 last_updated_ts INTEGER NOT NULL,
                 snapshot_hash   TEXT NOT NULL,
                 mtime_ns        INTEGER NOT NULL,
                 size_bytes      INTEGER NOT NULL,
                 updated_at      TEXT NOT NULL
             );
INSERT INTO "source_checkpoints" VALUES('json-lines:ses_807802bb9b09d65e6d7843b6aa15f620','otlp','',0,0,'',0,24,0,0,'',0,0,'2026-12-22T23:16:55.310Z');
INSERT INTO "source_checkpoints" VALUES('json-lines:ses_c5dd3f25e8296d049b6664db3f9dae4e','otlp','',0,0,'',0,20,0,0,'',0,0,'2026-12-22T23:16:55.344Z');
CREATE TABLE uploads (
                 id           INTEGER PRIMARY KEY AUTOINCREMENT,
                 batch_key    TEXT NOT NULL,
                 server       TEXT NOT NULL,
                 events       INTEGER NOT NULL,
                 bytes        INTEGER NOT NULL,
                 source_path  TEXT NOT NULL,
                 made_by      TEXT NOT NULL,
                 state        TEXT NOT NULL CHECK (state IN ('waiting','refused')),
                 attempts     INTEGER NOT NULL DEFAULT 0,
                 next_try_ms  INTEGER NOT NULL DEFAULT 0,
                 reason       TEXT,
                 payload      BLOB NOT NULL,
                 UNIQUE (batch_key, server)
             );
DELETE FROM "sqlite_sequence";
INSERT INTO "sqlite_sequence" VALUES('uploads',8);
COMMIT;
