/*
 * Copyright (c) 2026 OceanBase.
 *
 * Licensed under the Apache License, Version 2.0 (the "License");
 * you may not use this file except in compliance with the License.
 * You may obtain a copy of the License at
 *
 *     http://www.apache.org/licenses/LICENSE-2.0
 *
 * Unless required by applicable law or agreed to in writing, software
 * distributed under the License is distributed on an "AS IS" BASIS,
 * WITHOUT WARRANTIES OR CONDITIONS OF ANY KIND, either express or implied.
 * See the License for the specific language governing permissions and
 * limitations under the License.
 */

import java.io.IOException;
import java.io.StringReader;
import java.io.StringWriter;
import java.io.UnsupportedEncodingException;
import java.math.BigDecimal;
import java.net.URI;
import java.net.URLDecoder;
import java.nio.charset.StandardCharsets;
import java.nio.file.Files;
import java.nio.file.Path;
import java.nio.file.Paths;
import java.sql.Array;
import java.sql.Connection;
import java.sql.DatabaseMetaData;
import java.sql.Date;
import java.sql.DriverManager;
import java.sql.PreparedStatement;
import java.sql.ResultSet;
import java.sql.ResultSetMetaData;
import java.sql.SQLException;
import java.sql.Savepoint;
import java.sql.Statement;
import java.sql.Timestamp;
import java.sql.Types;
import java.time.OffsetDateTime;
import java.util.ArrayList;
import java.util.Arrays;
import java.util.HashSet;
import java.util.List;
import java.util.Properties;
import java.util.Set;
import java.util.UUID;

import org.postgresql.PGConnection;
import org.postgresql.copy.CopyManager;
import org.postgresql.util.PGobject;

public class PgJdbcCompatTest {
    private interface TestBody {
        void run(String schema) throws Exception;
    }

    private static final class TestCaseResult {
        final String name;
        final Throwable error;
        final double durationSec;

        TestCaseResult(String name, Throwable error, double durationSec) {
            this.name = name;
            this.error = error;
            this.durationSec = durationSec;
        }
    }

    private static final class DbConfig {
        final String jdbcUrl;
        final Properties baseProps;

        DbConfig(String jdbcUrl, Properties baseProps) {
            this.jdbcUrl = jdbcUrl;
            this.baseProps = baseProps;
        }
    }

    private static DbConfig parseDatabaseUrl(String rawUrl) throws UnsupportedEncodingException {
        if (rawUrl == null || rawUrl.trim().isEmpty()) {
            throw new IllegalArgumentException("DATABASE_URL environment variable is required");
        }
        URI uri = URI.create(rawUrl.trim());
        String scheme = uri.getScheme();
        if (!"postgresql".equals(scheme) && !"postgres".equals(scheme)) {
            throw new IllegalArgumentException("Unsupported DATABASE_URL scheme: " + scheme);
        }
        String host = uri.getHost();
        if (host == null || host.isEmpty()) {
            throw new IllegalArgumentException("DATABASE_URL is missing host");
        }
        int port = uri.getPort() > 0 ? uri.getPort() : 5432;
        String path = uri.getPath();
        if (path == null || path.isEmpty() || "/".equals(path)) {
            path = "/postgres";
        }
        String query = uri.getRawQuery();
        String jdbcUrl = "jdbc:postgresql://" + host + ":" + port + path
                + (query != null && !query.isEmpty() ? "?" + query : "");

        Properties props = new Properties();
        String userInfo = uri.getRawUserInfo();
        if (userInfo != null && !userInfo.isEmpty()) {
            int colon = userInfo.indexOf(':');
            if (colon >= 0) {
                props.setProperty("user", URLDecoder.decode(userInfo.substring(0, colon), "UTF-8"));
                props.setProperty("password", URLDecoder.decode(userInfo.substring(colon + 1), "UTF-8"));
            } else {
                props.setProperty("user", URLDecoder.decode(userInfo, "UTF-8"));
            }
        }
        props.setProperty("connectTimeout", "5");
        props.setProperty("socketTimeout", "30");
        return new DbConfig(jdbcUrl, props);
    }

    private static Connection open(DbConfig cfg, String prepareThreshold) throws SQLException {
        Properties props = new Properties();
        props.putAll(cfg.baseProps);
        if (prepareThreshold != null) {
            props.setProperty("prepareThreshold", prepareThreshold);
        }
        return DriverManager.getConnection(cfg.jdbcUrl, props);
    }

    private static void require(boolean ok, String message) {
        if (!ok) {
            throw new AssertionError(message);
        }
    }

    private static String normalizeJson(String value) {
        return value == null ? null : value.replaceAll("\\s+", "");
    }

    private static void exec(Connection conn, String sql) throws SQLException {
        try (Statement st = conn.createStatement()) {
            st.execute(sql);
        }
    }

    private static String quoteIdent(String ident) {
        return "\"" + ident.replace("\"", "\"\"") + "\"";
    }

    private static void createSchema(DbConfig cfg, String schema) throws SQLException {
        try (Connection conn = open(cfg, null)) {
            exec(conn, "CREATE SCHEMA " + quoteIdent(schema));
        }
    }

    private static void dropSchemaQuietly(DbConfig cfg, String schema) {
        try (Connection conn = open(cfg, null)) {
            exec(conn, "DROP SCHEMA IF EXISTS " + quoteIdent(schema) + " CASCADE");
        } catch (Throwable ignored) {
            // Keep primary test failure intact.
        }
    }

    private static TestCaseResult runIsolated(DbConfig cfg, String name, TestBody body) {
        long startNs = System.nanoTime();
        String shortName = name.toLowerCase().replaceAll("[^a-z0-9_]", "_");
        if (shortName.length() > 24) {
            shortName = shortName.substring(0, 24);
        }
        String schema = "pgjdbc_eco_" + shortName + "_" + (System.nanoTime() & 0x7fffffffL);
        Throwable failure = null;
        try {
            createSchema(cfg, schema);
            body.run(schema);
        } catch (Throwable t) {
            failure = t;
        } finally {
            dropSchemaQuietly(cfg, schema);
        }
        double durationSec = (System.nanoTime() - startNs) / 1_000_000_000.0;
        return new TestCaseResult(name, failure, durationSec);
    }

    private static void testPreparedStatementThresholdAndBinaryTypes(DbConfig cfg, String schema) throws Exception {
        String table = quoteIdent(schema) + ".typed_rows";
        BigDecimal numVal = new BigDecimal("9007199254740993.010200");
        byte[] rawVal = new byte[]{0, -1, 65, 127};
        Date dateVal = Date.valueOf("2024-02-29");
        OffsetDateTime tsVal = OffsetDateTime.parse("2024-02-29T10:59:59.123456Z");
        UUID uuidVal = UUID.fromString("550e8400-e29b-41d4-a716-446655440000");
        String jsonVal = "{\"a\":1,\"b\":\"ok\"}";
        Integer[] i4ArrVal = new Integer[]{1, null, 3};
        String[] txtArrVal = new String[]{"x", null, "z"};

        try (Connection conn = open(cfg, "1")) {
            exec(conn, "CREATE TABLE " + table + " ("
                    + "id SERIAL PRIMARY KEY, "
                    + "i4 INT, "
                    + "i8 BIGINT, "
                    + "num NUMERIC(24,6), "
                    + "f8 DOUBLE PRECISION, "
                    + "flag BOOLEAN, "
                    + "txt TEXT, "
                    + "raw BYTEA, "
                    + "d DATE, "
                    + "ts TIMESTAMPTZ, "
                    + "u UUID, "
                    + "jb JSONB, "
                    + "i4_arr INT[], "
                    + "txt_arr TEXT[])");

            String insertSql = "INSERT INTO " + table
                    + " (i4, i8, num, f8, flag, txt, raw, d, ts, u, jb, i4_arr, txt_arr)"
                    + " VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?)";
            try (PreparedStatement ps = conn.prepareStatement(insertSql, Statement.RETURN_GENERATED_KEYS)) {
                PGobject jb = new PGobject();
                jb.setType("jsonb");
                jb.setValue(jsonVal);
                Array i4Arr = conn.createArrayOf("int4", i4ArrVal);
                Array txtArr = conn.createArrayOf("text", txtArrVal);

                ps.setInt(1, 42);
                ps.setLong(2, 9007199254740993L);
                ps.setBigDecimal(3, numVal);
                ps.setDouble(4, 3.25d);
                ps.setBoolean(5, true);
                ps.setString(6, "hello-pgjdbc");
                ps.setBytes(7, rawVal);
                ps.setDate(8, dateVal);
                ps.setObject(9, tsVal);
                ps.setObject(10, uuidVal);
                ps.setObject(11, jb);
                ps.setArray(12, i4Arr);
                ps.setArray(13, txtArr);
                require(ps.executeUpdate() == 1, "first insert count != 1");
                try (ResultSet keys = ps.getGeneratedKeys()) {
                    require(keys.next(), "missing generated key for row 1");
                    require(keys.getInt(1) == 1, "expected generated key 1, got " + keys.getInt(1));
                }

                ps.setNull(1, Types.INTEGER);
                ps.setNull(2, Types.BIGINT);
                ps.setNull(3, Types.NUMERIC);
                ps.setNull(4, Types.DOUBLE);
                ps.setNull(5, Types.BOOLEAN);
                ps.setNull(6, Types.VARCHAR);
                ps.setNull(7, Types.BINARY);
                ps.setNull(8, Types.DATE);
                ps.setNull(9, Types.TIMESTAMP_WITH_TIMEZONE);
                ps.setNull(10, Types.OTHER);
                ps.setNull(11, Types.OTHER);
                ps.setNull(12, Types.ARRAY);
                ps.setNull(13, Types.ARRAY);
                require(ps.executeUpdate() == 1, "second insert count != 1");
                try (ResultSet keys = ps.getGeneratedKeys()) {
                    require(keys.next(), "missing generated key for row 2");
                    require(keys.getInt(1) == 2, "expected generated key 2, got " + keys.getInt(1));
                }
            }

            String selectSql = "SELECT id, i4, i8, num, f8, flag, txt, raw, d, ts, u, jb, i4_arr, txt_arr "
                    + "FROM " + table + " WHERE id >= ? ORDER BY id";
            String[] expectedCols = new String[]{
                    "id", "i4", "i8", "num", "f8", "flag", "txt", "raw", "d", "ts", "u", "jb", "i4_arr", "txt_arr"
            };
            String[] expectedTypes = new String[]{
                    "serial", "int4", "int8", "numeric", "float8", "bool", "text", "bytea", "date",
                    "timestamptz", "uuid", "jsonb", "_int4", "_text"
            };
            try (PreparedStatement ps = conn.prepareStatement(selectSql)) {
                ps.setInt(1, 1);
                // Execute twice so prepareThreshold=1 exercises server-side prepared reuse & binary decoding.
                for (int round = 0; round < 2; round++) {
                    try (ResultSet rs = ps.executeQuery()) {
                        ResultSetMetaData md = rs.getMetaData();
                        require(md.getColumnCount() == expectedCols.length,
                                "round " + round + " column count mismatch: " + md.getColumnCount());
                        for (int i = 0; i < expectedCols.length; i++) {
                            require(expectedCols[i].equals(md.getColumnName(i + 1)),
                                    "column name mismatch at " + (i + 1) + ": " + md.getColumnName(i + 1));
                            require(expectedTypes[i].equals(md.getColumnTypeName(i + 1)),
                                    "column type mismatch for " + expectedCols[i] + ": " + md.getColumnTypeName(i + 1));
                        }

                        require(rs.next(), "round " + round + " missing row 1");
                        require(rs.getInt("id") == 1, "row 1 id mismatch");
                        require(rs.getInt("i4") == 42, "row 1 i4 mismatch");
                        require(rs.getLong("i8") == 9007199254740993L, "row 1 i8 mismatch");
                        require(numVal.equals(rs.getBigDecimal("num")), "row 1 numeric mismatch: " + rs.getBigDecimal("num"));
                        require(Double.compare(3.25d, rs.getDouble("f8")) == 0, "row 1 f8 mismatch");
                        require(rs.getBoolean("flag"), "row 1 bool mismatch");
                        require("hello-pgjdbc".equals(rs.getString("txt")), "row 1 text mismatch");
                        require(Arrays.equals(rawVal, rs.getBytes("raw")), "row 1 bytea mismatch");
                        require(dateVal.equals(rs.getDate("d")), "row 1 date mismatch: " + rs.getDate("d"));
                        Timestamp actualTs = rs.getTimestamp("ts");
                        require(actualTs != null && tsVal.toInstant().equals(actualTs.toInstant()),
                                "row 1 timestamptz mismatch: " + actualTs);
                        require(uuidVal.equals(rs.getObject("u", UUID.class)), "row 1 uuid mismatch");
                        require(normalizeJson(jsonVal).equals(normalizeJson(rs.getString("jb"))),
                                "row 1 jsonb mismatch: " + rs.getString("jb"));
                        Object[] actualI4Arr = (Object[]) rs.getArray("i4_arr").getArray();
                        require(Arrays.equals(i4ArrVal, actualI4Arr),
                                "row 1 int[] mismatch: " + Arrays.toString(actualI4Arr));
                        Object[] actualTxtArr = (Object[]) rs.getArray("txt_arr").getArray();
                        require(Arrays.equals(txtArrVal, actualTxtArr),
                                "row 1 text[] mismatch: " + Arrays.toString(actualTxtArr));

                        require(rs.next(), "round " + round + " missing row 2");
                        require(rs.getInt("id") == 2, "row 2 id mismatch");
                        for (int col = 2; col <= expectedCols.length; col++) {
                            Object val = rs.getObject(col);
                            require(val == null && rs.wasNull(),
                                    "round " + round + " expected NULL for column " + expectedCols[col - 1]);
                        }
                        require(!rs.next(), "round " + round + " unexpected extra row");
                    }
                }
            }
        }
    }

    private static void testBatchInsertAndUpdate(DbConfig cfg, String schema) throws Exception {
        String table = quoteIdent(schema) + ".batch_items";
        try (Connection conn = open(cfg, "1")) {
            exec(conn, "CREATE TABLE " + table + " (id INT PRIMARY KEY, name TEXT NOT NULL, score INT NOT NULL)");

            try (PreparedStatement ins = conn.prepareStatement(
                    "INSERT INTO " + table + " (id, name, score) VALUES (?, ?, ?)")) {
                for (int i = 1; i <= 5; i++) {
                    ins.setInt(1, i);
                    ins.setString(2, "item-" + i);
                    ins.setInt(3, i * 10);
                    ins.addBatch();
                }
                int[] counts = ins.executeBatch();
                require(counts.length == 5, "expected 5 insert batch counts, got " + counts.length);
                for (int i = 0; i < counts.length; i++) {
                    require(counts[i] >= 0, "unexpected insert batch count at " + i + ": " + counts[i]);
                }
            }

            try (PreparedStatement upd = conn.prepareStatement(
                    "UPDATE " + table + " SET score = score + ? WHERE id = ?")) {
                for (int i = 1; i <= 3; i++) {
                    upd.setInt(1, 5);
                    upd.setInt(2, i);
                    upd.addBatch();
                }
                int[] counts = upd.executeBatch();
                require(counts.length == 3, "expected 3 update batch counts, got " + counts.length);
                for (int i = 0; i < counts.length; i++) {
                    require(counts[i] == 1, "expected update count 1 at " + i + ", got " + counts[i]);
                }
            }

            try (Statement st = conn.createStatement();
                 ResultSet rs = st.executeQuery("SELECT id, score FROM " + table + " ORDER BY id")) {
                int[] expected = new int[]{15, 25, 35, 40, 50};
                int count = 0;
                while (rs.next()) {
                    require(rs.getInt("id") == count + 1, "unexpected id at row " + count);
                    require(rs.getInt("score") == expected[count],
                            "score mismatch for id=" + (count + 1) + ": " + rs.getInt("score"));
                    count++;
                }
                require(count == 5, "expected 5 persisted rows, got " + count);
            }
        }
    }

    private static void testTransactionSavepointAndErrorRecovery(DbConfig cfg, String schema) throws Exception {
        String table = quoteIdent(schema) + ".tx_items";
        try (Connection conn = open(cfg, null)) {
            exec(conn, "CREATE TABLE " + table + " (id INT PRIMARY KEY, label TEXT NOT NULL)");
            conn.setAutoCommit(false);
            try (PreparedStatement ins = conn.prepareStatement(
                    "INSERT INTO " + table + " (id, label) VALUES (?, ?)")) {
                ins.setInt(1, 1);
                ins.setString(2, "before");
                ins.executeUpdate();

                Savepoint sp = conn.setSavepoint("sp1");
                ins.setInt(1, 2);
                ins.setString(2, "inside");
                ins.executeUpdate();

                boolean sawDupKey = false;
                try {
                    ins.setInt(1, 1);
                    ins.setString(2, "dup");
                    ins.executeUpdate();
                } catch (SQLException ex) {
                    require("23505".equals(ex.getSQLState()),
                            "expected SQLState 23505, got " + ex.getSQLState() + ": " + ex.getMessage());
                    sawDupKey = true;
                }
                require(sawDupKey, "expected duplicate key violation");

                conn.rollback(sp);
                ins.setInt(1, 3);
                ins.setString(2, "after");
                ins.executeUpdate();
                conn.commit();
            } finally {
                conn.setAutoCommit(true);
            }

            List<Integer> ids = new ArrayList<>();
            try (Statement st = conn.createStatement();
                 ResultSet rs = st.executeQuery("SELECT id FROM " + table + " ORDER BY id")) {
                while (rs.next()) {
                    ids.add(rs.getInt(1));
                }
            }
            require(Arrays.asList(1, 3).equals(ids), "expected persisted ids [1, 3], got " + ids);
        }
    }

    private static void testDatabaseMetaDataIntrospection(DbConfig cfg, String schema) throws Exception {
        String parent = quoteIdent(schema) + ".parent";
        String child = quoteIdent(schema) + ".child";
        try (Connection conn = open(cfg, null)) {
            exec(conn, "CREATE TABLE " + parent
                    + " (id INT PRIMARY KEY, code TEXT UNIQUE, val INT NOT NULL)");
            exec(conn, "CREATE INDEX idx_parent_val ON " + parent + " (val)");
            exec(conn, "CREATE TABLE " + child
                    + " (id INT PRIMARY KEY, parent_id INT REFERENCES " + parent + "(id))");

            DatabaseMetaData md = conn.getMetaData();
            String product = md.getDatabaseProductName();
            require(product != null && !product.isEmpty(), "empty database product name");
            require(md.getDatabaseMajorVersion() > 0,
                    "invalid database major version: " + md.getDatabaseMajorVersion());

            Set<String> schemas = new HashSet<>();
            try (ResultSet rs = md.getSchemas(null, schema)) {
                while (rs.next()) {
                    schemas.add(rs.getString("TABLE_SCHEM"));
                }
            }
            require(schemas.contains(schema), "getSchemas missing " + schema + ", got " + schemas);

            Set<String> tables = new HashSet<>();
            try (ResultSet rs = md.getTables(null, schema, "%", new String[]{"TABLE"})) {
                while (rs.next()) {
                    tables.add(rs.getString("TABLE_NAME"));
                }
            }
            require(tables.contains("parent") && tables.contains("child"),
                    "getTables missing parent/child, got " + tables);

            Set<String> columns = new HashSet<>();
            try (ResultSet rs = md.getColumns(null, schema, "parent", "%")) {
                while (rs.next()) {
                    columns.add(rs.getString("COLUMN_NAME"));
                }
            }
            require(columns.contains("id") && columns.contains("code") && columns.contains("val"),
                    "getColumns missing expected columns, got " + columns);

            Set<String> pkCols = new HashSet<>();
            try (ResultSet rs = md.getPrimaryKeys(null, schema, "parent")) {
                while (rs.next()) {
                    pkCols.add(rs.getString("COLUMN_NAME"));
                }
            }
            require(pkCols.contains("id"), "getPrimaryKeys missing id, got " + pkCols);

            Set<String> indexes = new HashSet<>();
            try (ResultSet rs = md.getIndexInfo(null, schema, "parent", false, false)) {
                while (rs.next()) {
                    String idxName = rs.getString("INDEX_NAME");
                    if (idxName != null) {
                        indexes.add(idxName);
                    }
                }
            }
            require(indexes.contains("idx_parent_val"),
                    "getIndexInfo missing idx_parent_val, got " + indexes);

            boolean foundFk = false;
            try (ResultSet rs = md.getImportedKeys(null, schema, "child")) {
                while (rs.next()) {
                    if ("parent".equals(rs.getString("PKTABLE_NAME"))
                            && "id".equals(rs.getString("PKCOLUMN_NAME"))
                            && "parent_id".equals(rs.getString("FKCOLUMN_NAME"))) {
                        foundFk = true;
                    }
                }
            }
            require(foundFk, "getImportedKeys missing child.parent_id -> parent.id");
        }
    }

    private static void testCopyManagerTextRoundtrip(DbConfig cfg, String schema) throws Exception {
        String table = quoteIdent(schema) + ".copy_items";
        try (Connection conn = open(cfg, null)) {
            exec(conn, "CREATE TABLE " + table + " (id INT, label TEXT)");
            CopyManager copy = conn.unwrap(PGConnection.class).getCopyAPI();
            long copiedIn = copy.copyIn(
                    "COPY " + table + " (id, label) FROM STDIN",
                    new StringReader("1\talpha\n2\tbeta\n"));
            require(copiedIn == 2L, "expected copyIn count 2, got " + copiedIn);

            StringWriter out = new StringWriter();
            long copiedOut = copy.copyOut(
                    "COPY (SELECT id, label FROM " + table + " ORDER BY id) TO STDOUT",
                    out);
            require(copiedOut == 2L, "expected copyOut count 2, got " + copiedOut);
            String payload = out.toString();
            require(payload.contains("1\talpha") && payload.contains("2\tbeta"),
                    "unexpected copyOut payload: " + payload);
        }
    }

    private static void testServerCursorSetFetchSize(DbConfig cfg, String schema) throws Exception {
        String table = quoteIdent(schema) + ".cursor_items";
        try (Connection conn = open(cfg, null)) {
            exec(conn, "CREATE TABLE " + table + " (id INT PRIMARY KEY, body TEXT NOT NULL)");
            try (PreparedStatement ins = conn.prepareStatement(
                    "INSERT INTO " + table + " (id, body) VALUES (?, ?)")) {
                for (int i = 1; i <= 7; i++) {
                    ins.setInt(1, i);
                    ins.setString(2, "row-" + i);
                    ins.addBatch();
                }
                ins.executeBatch();
            }

            conn.setAutoCommit(false);
            try (PreparedStatement ps = conn.prepareStatement(
                    "SELECT id, body FROM " + table + " ORDER BY id")) {
                ps.setFetchSize(2);
                try (ResultSet rs = ps.executeQuery()) {
                    int count = 0;
                    while (rs.next()) {
                        count++;
                        require(rs.getInt("id") == count,
                                "cursor id mismatch at row " + count + ": " + rs.getInt("id"));
                        require(("row-" + count).equals(rs.getString("body")),
                                "cursor body mismatch at row " + count + ": " + rs.getString("body"));
                    }
                    require(count == 7, "expected 7 cursor rows, got " + count);
                }
            }
            conn.commit();
        }
    }

    private static String escapeXml(String raw) {
        if (raw == null) {
            return "";
        }
        StringBuilder sb = new StringBuilder(raw.length() + 16);
        for (int i = 0; i < raw.length(); i++) {
            char c = raw.charAt(i);
            switch (c) {
                case '&':
                    sb.append("&amp;");
                    break;
                case '<':
                    sb.append("&lt;");
                    break;
                case '>':
                    sb.append("&gt;");
                    break;
                case '"':
                    sb.append("&quot;");
                    break;
                case '\'':
                    sb.append("&apos;");
                    break;
                default:
                    if (c == '\t' || c == '\n' || c == '\r' || c >= 0x20) {
                        sb.append(c);
                    }
                    break;
            }
        }
        return sb.toString();
    }

    private static String formatFailureMessage(Throwable t) {
        StringBuilder sb = new StringBuilder();
        sb.append(t.getClass().getSimpleName());
        if (t instanceof SQLException) {
            String state = ((SQLException) t).getSQLState();
            if (state != null && !state.isEmpty()) {
                sb.append(" [SQLState=").append(state).append("]");
            }
        }
        if (t.getMessage() != null && !t.getMessage().isEmpty()) {
            sb.append(": ").append(t.getMessage());
        }
        return sb.toString();
    }

    private static void writeJunitXml(Path xmlPath, List<TestCaseResult> results) throws IOException {
        int failures = 0;
        for (TestCaseResult r : results) {
            if (r.error != null) {
                failures++;
            }
        }
        StringBuilder xml = new StringBuilder();
        xml.append("<?xml version=\"1.0\" encoding=\"utf-8\"?>\n");
        xml.append("<testsuite name=\"pgjdbc\" tests=\"").append(results.size())
                .append("\" failures=\"").append(failures)
                .append("\" errors=\"0\" skipped=\"0\">\n");
        for (TestCaseResult r : results) {
            xml.append("  <testcase classname=\"PgJdbcCompatTest\" name=\"")
                    .append(escapeXml(r.name))
                    .append("\" time=\"").append(String.format(java.util.Locale.ROOT, "%.3f", r.durationSec))
                    .append("\"");
            if (r.error == null) {
                xml.append(" />\n");
            } else {
                String msg = escapeXml(formatFailureMessage(r.error));
                StringWriter traceWriter = new StringWriter();
                r.error.printStackTrace(new java.io.PrintWriter(traceWriter));
                xml.append(">\n    <failure type=\"")
                        .append(escapeXml(r.error.getClass().getName()))
                        .append("\" message=\"").append(msg).append("\">")
                        .append(escapeXml(traceWriter.toString()))
                        .append("</failure>\n  </testcase>\n");
            }
        }
        xml.append("</testsuite>\n");
        if (xmlPath.getParent() != null) {
            Files.createDirectories(xmlPath.getParent());
        }
        Files.write(xmlPath, xml.toString().getBytes(StandardCharsets.UTF_8));
    }

    public static void main(String[] args) throws Exception {
        if (args.length < 1) {
            System.err.println("Usage: java PgJdbcCompatTest <junit_xml_path>");
            System.exit(2);
        }
        Path xmlPath = Paths.get(args[0]);
        final DbConfig cfg = parseDatabaseUrl(System.getenv("DATABASE_URL"));

        List<TestCaseResult> results = new ArrayList<>();
        results.add(runIsolated(cfg, "testPreparedStatementThresholdAndBinaryTypes",
                new TestBody() {
                    @Override
                    public void run(String schema) throws Exception {
                        testPreparedStatementThresholdAndBinaryTypes(cfg, schema);
                    }
                }));
        results.add(runIsolated(cfg, "testBatchInsertAndUpdate",
                new TestBody() {
                    @Override
                    public void run(String schema) throws Exception {
                        testBatchInsertAndUpdate(cfg, schema);
                    }
                }));
        results.add(runIsolated(cfg, "testTransactionSavepointAndErrorRecovery",
                new TestBody() {
                    @Override
                    public void run(String schema) throws Exception {
                        testTransactionSavepointAndErrorRecovery(cfg, schema);
                    }
                }));
        results.add(runIsolated(cfg, "testDatabaseMetaDataIntrospection",
                new TestBody() {
                    @Override
                    public void run(String schema) throws Exception {
                        testDatabaseMetaDataIntrospection(cfg, schema);
                    }
                }));
        results.add(runIsolated(cfg, "testCopyManagerTextRoundtrip",
                new TestBody() {
                    @Override
                    public void run(String schema) throws Exception {
                        testCopyManagerTextRoundtrip(cfg, schema);
                    }
                }));
        results.add(runIsolated(cfg, "testServerCursorSetFetchSize",
                new TestBody() {
                    @Override
                    public void run(String schema) throws Exception {
                        testServerCursorSetFetchSize(cfg, schema);
                    }
                }));

        writeJunitXml(xmlPath, results);

        int failed = 0;
        for (TestCaseResult r : results) {
            if (r.error == null) {
                System.out.println("[pgjdbc] PASS " + r.name);
            } else {
                failed++;
                System.out.println("[pgjdbc] FAIL " + r.name + " - " + formatFailureMessage(r.error));
            }
        }
        System.exit(failed > 0 ? 1 : 0);
    }
}
