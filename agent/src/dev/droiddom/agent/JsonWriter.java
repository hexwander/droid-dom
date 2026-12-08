package dev.droiddom.agent;

/**
 * Minimal zero-dependency fast JSON escaping & building utility to keep droiddom-agent.jar < 20KB.
 */
public final class JsonWriter {
    private final StringBuilder sb;

    public JsonWriter(int initialCapacity) {
        this.sb = new StringBuilder(initialCapacity);
    }

    public JsonWriter beginObj() {
        sb.append('{');
        return this;
    }

    public JsonWriter endObj() {
        trimTrailingComma();
        sb.append('}');
        return this;
    }

    public JsonWriter beginArr() {
        sb.append('[');
        return this;
    }

    public JsonWriter endArr() {
        trimTrailingComma();
        sb.append(']');
        return this;
    }

    public JsonWriter key(String k) {
        writeEscapedString(k);
        sb.append(':');
        return this;
    }

    public JsonWriter kv(String k, String v) {
        if (v == null || v.isEmpty()) return this;
        key(k);
        writeEscapedString(v);
        sb.append(',');
        return this;
    }

    public JsonWriter kvAlways(String k, String v) {
        key(k);
        writeEscapedString(v == null ? "" : v);
        sb.append(',');
        return this;
    }

    public JsonWriter kv(String k, long v) {
        key(k);
        sb.append(v).append(',');
        return this;
    }

    public JsonWriter kv(String k, boolean v) {
        key(k);
        sb.append(v).append(',');
        return this;
    }

    public JsonWriter kvTrue(String k, boolean v) {
        if (!v) return this;
        key(k);
        sb.append("true,");
        return this;
    }

    public JsonWriter comma() {
        sb.append(',');
        return this;
    }

    public JsonWriter strVal(String s) {
        writeEscapedString(s == null ? "" : s);
        sb.append(',');
        return this;
    }

    public JsonWriter intArr4(String k, int a, int b, int c, int d) {
        key(k);
        sb.append('[').append(a).append(',').append(b).append(',').append(c).append(',').append(d).append("],");
        return this;
    }

    private void trimTrailingComma() {
        int len = sb.length();
        if (len > 0 && sb.charAt(len - 1) == ',') {
            sb.setLength(len - 1);
        }
    }

    private static final char[] HEX = "0123456789abcdef".toCharArray();

    private void writeEscapedString(String s) {
        sb.append('"');
        for (int i = 0, n = s.length(); i < n; i++) {
            char c = s.charAt(i);
            switch (c) {
                case '"':
                    sb.append("\\\"");
                    break;
                case '\\':
                    sb.append("\\\\");
                    break;
                case '\b':
                    sb.append("\\b");
                    break;
                case '\f':
                    sb.append("\\f");
                    break;
                case '\n':
                    sb.append("\\n");
                    break;
                case '\r':
                    sb.append("\\r");
                    break;
                case '\t':
                    sb.append("\\t");
                    break;
                default:
                    if (c < 0x20) {
                        sb.append("\\u00")
                                .append(HEX[(c >>> 4) & 0x0F])
                                .append(HEX[c & 0x0F]);
                    } else {
                        sb.append(c);
                    }
                    break;
            }
        }
        sb.append('"');
    }

    @Override
    public String toString() {
        return sb.toString();
    }
}
