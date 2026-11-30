import CSQLite
import Foundation

public struct SQLiteError: Error, CustomStringConvertible {
    public let code: Int32
    public let message: String
    public var description: String { "sqlite \(code): \(message)" }
}

/// [StateStore] on SQLite (WAL, `busy_timeout`), records as JSON next to the indexed
/// columns the queries use. The app and the upload extension open the same file in the
/// app-group container; SQLite's file locking serialises them.
public final class SQLiteStateStore: StateStore, @unchecked Sendable {
    private var db: OpaquePointer?
    /// Recursive: a transaction holds it for its whole duration, its statements re-enter it.
    private let lock = NSRecursiveLock()
    private let encoder: JSONEncoder = {
        let e = JSONEncoder()
        e.dateEncodingStrategy = .secondsSince1970
        return e
    }()
    private let decoder: JSONDecoder = {
        let d = JSONDecoder()
        d.dateDecodingStrategy = .secondsSince1970
        return d
    }()

    static let schemaVersion: Int32 = 2

    public init(path: String) throws {
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX
        var handle: OpaquePointer?
        let rc = sqlite3_open_v2(path, &handle, flags, nil)
        guard rc == SQLITE_OK, let handle else {
            let msg = handle.map { String(cString: sqlite3_errmsg($0)) } ?? "open failed"
            sqlite3_close(handle)
            throw SQLiteError(code: rc, message: msg)
        }
        db = handle
        sqlite3_busy_timeout(handle, 5000)
        try exec("PRAGMA journal_mode=WAL")
        try exec("PRAGMA synchronous=NORMAL")
        try migrate()
    }

    deinit { sqlite3_close(db) }

    private func migrate() throws {
        let version = try scalarInt("PRAGMA user_version") ?? 0
        if version >= Self.schemaVersion { return }
        if version < 1 { try migrateTo1() }
        if version < 2 { try migrateTo2() }
    }

    private func migrateTo2() throws {
        try exec("BEGIN IMMEDIATE")
        do {
            try exec("""
            CREATE TABLE IF NOT EXISTS pending_rekeys (
              old_id TEXT PRIMARY KEY,
              new_id TEXT NOT NULL,
              json BLOB NOT NULL
            ) STRICT;
            """)
            // Pre-release v1 builds kept the queue as a kv entry ([[old, new]]): carry it over.
            let legacyKey = "sync.pendingRekeys"
            if let data = try value(forKey: legacyKey) {
                // Undecodable or malformed: fail the migration (rolled back, data kept) rather
                // than lose deferred re-keys.
                let pairs = try JSONDecoder().decode([[String]].self, from: data)
                guard pairs.allSatisfy({ $0.count == 2 }) else {
                    throw SQLiteError(code: -1, message: "malformed legacy pending re-key queue")
                }
                for pair in pairs {
                    try addPendingRekey(PendingRekey(oldId: pair[0], newId: pair[1], snapshot: nil))
                }
                try setValue(nil, forKey: legacyKey)
            }
            try exec("PRAGMA user_version = 2")
            try exec("COMMIT")
        } catch {
            try? exec("ROLLBACK")
            throw error
        }
    }

    private func migrateTo1() throws {
        try exec("BEGIN IMMEDIATE")
        do {
            try exec("""
            CREATE TABLE IF NOT EXISTS assets (
              local_id TEXT PRIMARY KEY,
              cloud_id TEXT,
              needs_delta INTEGER NOT NULL,
              json BLOB NOT NULL
            ) STRICT;
            CREATE INDEX IF NOT EXISTS assets_delta ON assets(needs_delta) WHERE needs_delta = 1;
            CREATE INDEX IF NOT EXISTS assets_cloud ON assets(cloud_id) WHERE cloud_id IS NOT NULL;
            CREATE TABLE IF NOT EXISTS resources (
              key TEXT PRIMARY KEY,
              local_id TEXT NOT NULL,
              role_rank INTEGER NOT NULL,
              state TEXT NOT NULL,
              next_attempt_at REAL NOT NULL,
              updated_at REAL NOT NULL,
              owner_kind TEXT,
              owner_id TEXT,
              pending INTEGER NOT NULL DEFAULT 0,
              staged_file TEXT,
              json BLOB NOT NULL
            ) STRICT;
            CREATE INDEX IF NOT EXISTS resources_pending ON resources(pending) WHERE pending = 1;
            CREATE INDEX IF NOT EXISTS resources_local ON resources(local_id);
            CREATE INDEX IF NOT EXISTS resources_due ON resources(state, owner_kind, next_attempt_at);
            CREATE TABLE IF NOT EXISTS kv (key TEXT PRIMARY KEY, value BLOB NOT NULL) STRICT;
            CREATE TABLE IF NOT EXISTS history (id INTEGER PRIMARY KEY AUTOINCREMENT, json BLOB NOT NULL) STRICT;
            PRAGMA user_version = 1;
            """)
            try exec("COMMIT")
        } catch {
            try? exec("ROLLBACK")
            throw error
        }
    }

    // MARK: assets

    public func asset(_ localId: String) throws -> AssetRecord? {
        try queryOne("SELECT json FROM assets WHERE local_id = ?", [.text(localId)]).map(decodeAsset)
    }

    public func upsertAsset(_ asset: AssetRecord) throws {
        try run("""
            INSERT INTO assets(local_id, cloud_id, needs_delta, json) VALUES(?,?,?,?)
            ON CONFLICT(local_id) DO UPDATE SET cloud_id=excluded.cloud_id, needs_delta=excluded.needs_delta, json=excluded.json
            """, [.text(asset.localId), asset.cloudId.map(Value.text) ?? .null, .int(asset.needsDelta ? 1 : 0),
                  .blob(try encoder.encode(asset))])
    }

    public func deleteAsset(_ localId: String) throws {
        try transaction {
            try run("DELETE FROM resources WHERE local_id = ?", [.text(localId)])
            try run("DELETE FROM assets WHERE local_id = ?", [.text(localId)])
        }
    }

    public func allAssetIds() throws -> [String] {
        try queryRows("SELECT local_id FROM assets ORDER BY local_id", []).compactMap { $0.first?.text }
    }

    public func assetsNeedingDelta(limit: Int) throws -> [AssetRecord] {
        try queryRows("SELECT json FROM assets WHERE needs_delta = 1 ORDER BY local_id LIMIT ?", [.int(Int64(limit))])
            .compactMap { $0.first }.map(decodeAsset)
    }

    public func asset(cloudId: String) throws -> AssetRecord? {
        try queryOne("SELECT json FROM assets WHERE cloud_id = ? ORDER BY local_id LIMIT 1", [.text(cloudId)])
            .map(decodeAsset)
    }

    // MARK: resources

    public func resource(_ key: ResourceKey) throws -> ResourceRecord? {
        try queryOne("SELECT json FROM resources WHERE key = ?", [.text(key.id)]).map(decodeResource)
    }

    public func resources(of localId: String) throws -> [ResourceRecord] {
        try queryRows("SELECT json FROM resources WHERE local_id = ? ORDER BY role_rank", [.text(localId)])
            .compactMap { $0.first }.map(decodeResource)
    }

    public func upsertResource(_ resource: ResourceRecord, preservingPendingAction: Bool) throws {
        guard preservingPendingAction, resource.pendingAction == nil else { return try write(resource) }
        try transaction {
            var r = resource
            if let p = try self.resource(r.key)?.pendingAction { r.pendingAction = p }
            try write(r)
        }
    }

    private func write(_ r: ResourceRecord) throws {
        try run("""
            INSERT INTO resources(key, local_id, role_rank, state, next_attempt_at, updated_at, owner_kind, owner_id,
                                  pending, staged_file, json)
            VALUES(?,?,?,?,?,?,?,?,?,?,?)
            ON CONFLICT(key) DO UPDATE SET local_id=excluded.local_id, state=excluded.state,
              next_attempt_at=excluded.next_attempt_at, updated_at=excluded.updated_at, owner_kind=excluded.owner_kind,
              owner_id=excluded.owner_id, pending=excluded.pending, staged_file=excluded.staged_file, json=excluded.json
            """, [.text(r.key.id), .text(r.localId), .int(Int64(r.role.rank)), .text(r.state.rawValue),
                  .real(clampedTime(r.nextAttemptAt)), .real(clampedTime(r.updatedAt)),
                  r.owner.map { .text($0.kind.rawValue) } ?? .null, r.owner.map { .text($0.id) } ?? .null,
                  .int(r.pendingAction == nil ? 0 : 1), r.stagedFile.map(Value.text) ?? .null,
                  .blob(try encoder.encode(r))])
    }

    public func claim(_ key: ResourceKey, owner: TransferOwner) throws -> ResourceRecord? {
        var claimed: ResourceRecord?
        try transaction {
            guard var r = try resource(key), r.owner == nil || owner.sameClaim(r.owner) else { return }
            r.owner = owner
            try write(r)
            claimed = r
        }
        return claimed
    }

    public func modifyIfOwned(_ key: ResourceKey, by expected: TransferOwner, exactLease: Bool,
                              _ change: (inout ResourceRecord) -> Void) throws -> Bool {
        var done = false
        try transaction {
            guard var r = try resource(key), expected.sameClaim(r.owner),
                  !exactLease || r.owner?.since == expected.since else { return }
            change(&r)
            try write(r)
            done = true
        }
        return done
    }

    public func rekey(_ oldId: String, to newId: String, now: Date) throws -> Bool {
        var done = false
        try transaction {
            guard var a = try asset(oldId) else { return }
            let rs = try resources(of: oldId)
            if rs.contains(where: { $0.owner != nil }) { return }
            let moved = Rekey.moved(&a, rs, to: newId, now: now)
            try run("DELETE FROM resources WHERE local_id = ?", [.text(oldId)])
            try run("DELETE FROM assets WHERE local_id = ?", [.text(oldId)])
            try upsertAsset(a)
            for r in moved { try write(r) }
            done = true
        }
        return done
    }

    public func completePendingRekey(_ oldId: String, to newId: String, now: Date) throws -> CompletedRekey? {
        var result: CompletedRekey?
        try transaction {
            guard let row = try queryOne("SELECT json FROM pending_rekeys WHERE old_id = ? AND new_id = ?",
                                         [.text(oldId), .text(newId)])?.blob else { return }
            var pending = try decoder.decode(PendingRekey.self, from: row)
            guard !pending.completed, let staged = try foldBody(oldId, to: newId, now: now) else { return }
            // Same transaction: later snapshot updates for this row now fail (the scan merges
            // into the moved asset instead).
            pending.completed = true
            pending.completedAt = now
            try run("UPDATE pending_rekeys SET json = ? WHERE old_id = ?", [.blob(try encoder.encode(pending)), .text(oldId)])
            result = CompletedRekey(stagedFiles: staged, snapshot: pending.snapshot)
        }
        return result
    }

    public func rekeyFolding(_ oldId: String, to newId: String, now: Date) throws -> [String]? {
        try fold(oldId, to: newId, now: now, requirePending: false)
    }

    private func fold(_ oldId: String, to newId: String, now: Date, requirePending: Bool) throws -> [String]? {
        var result: [String]?
        try transaction { result = try foldBody(oldId, to: newId, now: now) }
        return result
    }

    /// The fold itself; the caller holds the transaction.
    private func foldBody(_ oldId: String, to newId: String, now: Date) throws -> [String]? {
        var result: [String]?
        do {
            guard var a = try asset(oldId) else { return nil }
            let rs = try resources(of: oldId)
            if rs.contains(where: { $0.owner != nil }) { return nil }
            var staged: [String] = []
            if let dest = try asset(newId) {
                let ds = try resources(of: newId)
                if dest.linked || ds.contains(where: { $0.owner != nil }) { return nil }
                staged = ds.compactMap(\.stagedFile)
                try run("DELETE FROM resources WHERE local_id = ?", [.text(newId)])
                try run("DELETE FROM assets WHERE local_id = ?", [.text(newId)])
            }
            let moved = Rekey.moved(&a, rs, to: newId, now: now)
            try run("DELETE FROM resources WHERE local_id = ?", [.text(oldId)])
            try run("DELETE FROM assets WHERE local_id = ?", [.text(oldId)])
            try upsertAsset(a)
            for r in moved { try write(r) }
            result = staged
        }
        return result
    }

    public func addPendingRekey(_ p: PendingRekey) throws {
        try run("""
            INSERT INTO pending_rekeys(old_id, new_id, json) VALUES(?,?,?)
            ON CONFLICT(old_id) DO UPDATE SET new_id=excluded.new_id, json=excluded.json
            """, [.text(p.oldId), .text(p.newId), .blob(try encoder.encode(p))])
    }

    public func pendingRekeys() throws -> [PendingRekey] {
        try queryRows("SELECT json FROM pending_rekeys ORDER BY old_id", []).compactMap { $0.first?.blob }
            .map { try decoder.decode(PendingRekey.self, from: $0) }
    }

    public func updatePendingRekeySnapshot(oldId: String, newId: String, snapshot: AssetSnapshot) throws -> Bool {
        var done = false
        try transaction {
            guard let row = try queryOne("SELECT json FROM pending_rekeys WHERE old_id = ? AND new_id = ?",
                                         [.text(oldId), .text(newId)])?.blob else { return }
            var pending = try decoder.decode(PendingRekey.self, from: row)
            guard !pending.completed else { return }
            pending.snapshot = snapshot
            try run("UPDATE pending_rekeys SET json = ? WHERE old_id = ? AND new_id = ?",
                    [.blob(try encoder.encode(pending)), .text(oldId), .text(newId)])
            done = true
        }
        return done
    }

    public func retargetPendingRekey(oldId: String, from expected: String, to newId: String,
                                     snapshot: AssetSnapshot?, now: Date) throws -> RetargetOutcome {
        var outcome = RetargetOutcome.stale
        try transaction {
            guard let row = try queryOne("SELECT json FROM pending_rekeys WHERE old_id = ? AND new_id = ?",
                                         [.text(oldId), .text(expected)])?.blob,
                  !(try decoder.decode(PendingRekey.self, from: row)).completed,
                  try asset(expected) == nil, try asset(oldId) != nil else { return }
            if let staged = try foldBody(oldId, to: newId, now: now) {
                try run("DELETE FROM pending_rekeys WHERE old_id = ?", [.text(oldId)])
                outcome = .moved(stagedFiles: staged)
            } else {
                try addPendingRekey(PendingRekey(oldId: oldId, newId: newId, snapshot: snapshot))
                outcome = .deferred
            }
        }
        return outcome
    }

    @discardableResult
    public func removePendingRekey(oldId: String, newId: String) throws -> Bool {
        // The change count is read under the (recursive) connection lock, before any other
        // thread's statement can run on this connection.
        lock.lock()
        defer { lock.unlock() }
        try run("DELETE FROM pending_rekeys WHERE old_id = ? AND new_id = ?", [.text(oldId), .text(newId)])
        return sqlite3_changes(db) > 0
    }

    public func completeIfOwned(_ r: ResourceRecord, by expected: TransferOwner,
                                updateAsset: (inout AssetRecord) -> Void) throws -> Bool {
        var done = false
        try transaction {
            guard let cur = try resource(r.key), expected.sameClaim(cur.owner) else { return }
            var next = r
            next.pendingAction = cur.pendingAction
            try write(next)
            if var a = try asset(r.localId) {
                updateAsset(&a)
                try upsertAsset(a)
            }
            done = true
        }
        return done
    }

    public func resourcesWithPendingAction() throws -> [ResourceRecord] {
        try queryRows("SELECT json FROM resources WHERE pending = 1 ORDER BY key", []).compactMap { $0.first }
            .map(decodeResource)
    }

    public func referencedStagedFiles() throws -> Set<String> {
        Set(try queryRows("SELECT staged_file FROM resources WHERE staged_file IS NOT NULL", []).compactMap { $0.first?.text })
    }

    public func deleteResource(_ key: ResourceKey) throws {
        try run("DELETE FROM resources WHERE key = ?", [.text(key.id)])
    }

    public func dueResources(state: ResourceState, now: Date, limit: Int, ownedBy: String?) throws -> [ResourceRecord] {
        try queryRows("""
            SELECT json FROM resources WHERE state = ? AND next_attempt_at <= ?
              AND (owner_kind IS NULL OR (? IS NOT NULL AND owner_id = ?))
            ORDER BY role_rank, updated_at LIMIT ?
            """, [.text(state.rawValue), .real(clampedTime(now)), ownedBy.map(Value.text) ?? .null,
                  ownedBy.map(Value.text) ?? .null, .int(Int64(limit))])
            .compactMap { $0.first }.map(decodeResource)
    }

    public func ownedResources(kind: TransferOwner.Kind) throws -> [ResourceRecord] {
        try queryRows("SELECT json FROM resources WHERE owner_kind = ? ORDER BY key", [.text(kind.rawValue)])
            .compactMap { $0.first }.map(decodeResource)
    }

    public func resourceCounts() throws -> [ResourceState: Int] {
        var out: [ResourceState: Int] = [:]
        for row in try queryRows("SELECT state, COUNT(*) FROM resources GROUP BY state", []) {
            if row.count == 2, let s = row[0].text.flatMap(ResourceState.init(rawValue:)), let n = row[1].int {
                out[s] = Int(n)
            }
        }
        return out
    }

    // MARK: kv, history

    public func value(forKey key: String) throws -> Data? {
        try queryOne("SELECT value FROM kv WHERE key = ?", [.text(key)])?.blob
    }

    public func setValue(_ value: Data?, forKey key: String) throws {
        if let value {
            try run("INSERT INTO kv(key, value) VALUES(?,?) ON CONFLICT(key) DO UPDATE SET value=excluded.value",
                    [.text(key), .blob(value)])
        } else {
            try run("DELETE FROM kv WHERE key = ?", [.text(key)])
        }
    }

    public func updateValue(forKey key: String, _ change: (Data?) throws -> Data?) throws {
        try transaction { try setValue(try change(try value(forKey: key)), forKey: key) }
    }

    public func appendHistory(_ entry: HistoryEntry) throws {
        try run("INSERT INTO history(json) VALUES(?)", [.blob(try encoder.encode(entry))])
    }

    public func history(limit: Int) throws -> [HistoryEntry] {
        try queryRows("SELECT json FROM history ORDER BY id DESC LIMIT ?", [.int(Int64(limit))])
            .compactMap { $0.first?.blob }.map { try decoder.decode(HistoryEntry.self, from: $0) }
    }

    public func pruneHistory(keep: Int) throws {
        try run("DELETE FROM history WHERE id <= (SELECT id FROM history ORDER BY id DESC LIMIT 1 OFFSET ?)",
                [.int(Int64(keep))])
    }

    // MARK: SQLite plumbing

    enum Value {
        case null, int(Int64), real(Double), text(String), blob(Data)
        var text: String? { if case .text(let s) = self { return s }; return nil }
        var int: Int64? { if case .int(let i) = self { return i }; return nil }
        var blob: Data? {
            switch self {
            case .blob(let d): return d
            case .text(let s): return Data(s.utf8)
            default: return nil
            }
        }
    }

    private func clampedTime(_ d: Date) -> Double {
        let t = d.timeIntervalSince1970
        return t.isFinite ? max(-1e12, min(1e12, t)) : 0
    }

    private func decodeAsset(_ v: Value) throws -> AssetRecord {
        guard let d = v.blob else { throw SQLiteError(code: -1, message: "asset row without json") }
        return try decoder.decode(AssetRecord.self, from: d)
    }

    private func decodeResource(_ v: Value) throws -> ResourceRecord {
        guard let d = v.blob else { throw SQLiteError(code: -1, message: "resource row without json") }
        return try decoder.decode(ResourceRecord.self, from: d)
    }

    private func error(_ rc: Int32) -> SQLiteError {
        SQLiteError(code: rc, message: db.map { String(cString: sqlite3_errmsg($0)) } ?? "closed")
    }

    private func exec(_ sql: String) throws {
        lock.lock()
        defer { lock.unlock() }
        var err: UnsafeMutablePointer<CChar>?
        let rc = sqlite3_exec(db, sql, nil, nil, &err)
        if rc != SQLITE_OK {
            let msg = err.map { String(cString: $0) } ?? "exec failed"
            sqlite3_free(err)
            throw SQLiteError(code: rc, message: msg)
        }
    }

    private func transaction(_ body: () throws -> Void) throws {
        // The connection is owned for the whole transaction (no other thread's statement can
        // land inside it); BEGIN IMMEDIATE serialises against other processes.
        lock.lock()
        defer { lock.unlock() }
        try exec("BEGIN IMMEDIATE")
        do {
            try body()
            try exec("COMMIT")
        } catch {
            try? exec("ROLLBACK")
            throw error
        }
    }

    private static let transient = unsafeBitCast(-1, to: sqlite3_destructor_type.self)

    private func withStatement<T>(_ sql: String, _ args: [Value], _ body: (OpaquePointer) throws -> T) throws -> T {
        lock.lock()
        defer { lock.unlock() }
        var stmt: OpaquePointer?
        let rc = sqlite3_prepare_v2(db, sql, -1, &stmt, nil)
        guard rc == SQLITE_OK, let stmt else { throw error(rc) }
        defer { sqlite3_finalize(stmt) }
        for (i, a) in args.enumerated() {
            let idx = Int32(i + 1)
            let brc: Int32
            switch a {
            case .null: brc = sqlite3_bind_null(stmt, idx)
            case .int(let v): brc = sqlite3_bind_int64(stmt, idx, v)
            case .real(let v): brc = sqlite3_bind_double(stmt, idx, v)
            case .text(let v): brc = sqlite3_bind_text(stmt, idx, v, -1, Self.transient)
            case .blob(let v):
                brc = v.withUnsafeBytes { p in
                    sqlite3_bind_blob(stmt, idx, p.baseAddress ?? UnsafeRawPointer(bitPattern: 1), Int32(v.count),
                                      Self.transient)
                }
            }
            guard brc == SQLITE_OK else { throw error(brc) }
        }
        return try body(stmt)
    }

    private func run(_ sql: String, _ args: [Value]) throws {
        try withStatement(sql, args) { stmt in
            let rc = sqlite3_step(stmt)
            guard rc == SQLITE_DONE || rc == SQLITE_ROW else { throw error(rc) }
        }
    }

    private func queryRows(_ sql: String, _ args: [Value]) throws -> [[Value]] {
        try withStatement(sql, args) { stmt in
            var rows: [[Value]] = []
            while true {
                let rc = sqlite3_step(stmt)
                if rc == SQLITE_DONE { break }
                guard rc == SQLITE_ROW else { throw error(rc) }
                var row: [Value] = []
                for c in 0..<sqlite3_column_count(stmt) {
                    switch sqlite3_column_type(stmt, c) {
                    case SQLITE_INTEGER: row.append(.int(sqlite3_column_int64(stmt, c)))
                    case SQLITE_FLOAT: row.append(.real(sqlite3_column_double(stmt, c)))
                    case SQLITE_TEXT: row.append(.text(String(cString: sqlite3_column_text(stmt, c))))
                    case SQLITE_BLOB:
                        let n = Int(sqlite3_column_bytes(stmt, c))
                        if let p = sqlite3_column_blob(stmt, c), n > 0 {
                            row.append(.blob(Data(bytes: p, count: n)))
                        } else {
                            row.append(.blob(Data()))
                        }
                    default: row.append(.null)
                    }
                }
                rows.append(row)
            }
            return rows
        }
    }

    private func queryOne(_ sql: String, _ args: [Value]) throws -> Value? {
        try queryRows(sql, args).first?.first
    }

    private func scalarInt(_ sql: String) throws -> Int64? {
        try queryOne(sql, [])?.int
    }
}
