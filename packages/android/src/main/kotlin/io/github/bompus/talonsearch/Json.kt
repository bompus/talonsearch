package io.github.bompus.talonsearch

import android.util.JsonReader
import android.util.JsonToken
import java.io.InputStream

/** Writes a value as JSON. What JSON does not know, such as a date, becomes its text. */
internal fun StringBuilder.appendJson(value: Any?): StringBuilder {
    when {
        value == null || value is Boolean -> append(value)
        value is ULong || value is UInt || value is UShort || value is UByte -> append(value)
        value is Number -> {
            require(value.toDouble().isFinite() || value !is Double && value !is Float) {
                "$value is no number that JSON can hold"
            }
            append(value)
        }
        value is Map<*, *> -> {
            append('{')
            value.entries.forEachIndexed { i, (name, inner) ->
                if (i > 0) append(',')
                appendText(name.toString()).append(':').appendJson(inner)
            }
            append('}')
        }
        value is Iterable<*> -> appendList(value.iterator())
        value.javaClass.isArray -> {
            val size = java.lang.reflect.Array.getLength(value)
            appendList((0 until size).asSequence().map { java.lang.reflect.Array.get(value, it) }.iterator())
        }
        else -> appendText(value.toString())
    }
    return this
}

private fun StringBuilder.appendList(values: Iterator<*>) {
    append('[')
    values.withIndex().forEach { (i, value) ->
        if (i > 0) append(',')
        appendJson(value)
    }
    append(']')
}

private fun StringBuilder.appendText(text: String): StringBuilder {
    append('"')
    for (c in text) {
        when {
            c == '"' || c == '\\' -> append('\\').append(c)
            c < ' ' -> append("\\u00").append(if (c.code < 16) "0" else "").append(c.code.toString(16))
            else -> append(c)
        }
    }
    return append('"')
}

/** Reads an object. Whole numbers become a `Long`, or a `BigInteger` when they are larger. */
internal fun readJson(from: InputStream): Map<String, Any?> = JsonReader(from.reader()).readObject()

private fun JsonReader.readObject(): Map<String, Any?> {
    val out = LinkedHashMap<String, Any?>()
    beginObject()
    while (hasNext()) out[nextName()] = readValue()
    endObject()
    return out
}

private fun JsonReader.readValue(): Any? =
    when (peek()) {
        JsonToken.BEGIN_OBJECT -> readObject()
        JsonToken.BEGIN_ARRAY -> {
            val out = ArrayList<Any?>()
            beginArray()
            while (hasNext()) out += readValue()
            endArray()
            out
        }
        JsonToken.BOOLEAN -> nextBoolean()
        JsonToken.NUMBER -> {
            val text = nextString()
            if (text.any { it == '.' || it == 'e' || it == 'E' }) {
                text.toDouble()
            } else {
                text.toLongOrNull() ?: text.toBigInteger()
            }
        }
        JsonToken.NULL -> {
            nextNull()
            null
        }
        else -> nextString()
    }
