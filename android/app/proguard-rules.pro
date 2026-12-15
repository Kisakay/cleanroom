# The native library calls back into nothing, but Kotlin calls these by name through JNI.
-keep class bzh.v.cleanroom.Native { *; }
