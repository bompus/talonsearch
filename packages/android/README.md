# TalonSearch for Android (`io.github.bompus.talonsearch`)

A Kotlin package that searches inside your app, without a server or a network. It has no dependencies but Kotlin's own library, and runs on ARM64 and x86-64 from Android 7.0 (API 24), also with memory pages of 16 KB.

```kotlin
val notes = TalonNativeIndex.openOrCreate(
    File(context.noBackupFilesDir, "notes"),
    mapOf("fields" to mapOf("name" to "title", "text" to "text", "folder" to "filter")),
)
notes.upsert(mapOf("id" to 1, "name" to "Packing list", "text" to "Tent and mug", "folder" to "Trips"))
val found = notes.search("mugs") { filter = mapOf("folder" to "Trips") }
```

- [Install it](https://docs.bompus.com/talonsearch/install/#kotlin-on-android): download `talonsearch-android-v0.1.0.aar` from [GitHub Releases](https://github.com/bompus/talonsearch/releases) or build it from source.
- [TalonSearch in an Android app](https://docs.bompus.com/talonsearch/android/): threads, errors, and what happens when Android ends the app.
