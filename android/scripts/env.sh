# Source this file to use the project-local toolchain:  . scripts/env.sh
# Everything lives under android/.toolchain (git-ignored); nothing is written to $HOME.
_gallery_android_root="$(cd "$(dirname "${BASH_SOURCE[0]:-$0}")/.." && pwd)"
_t="$_gallery_android_root/.toolchain"
export JAVA_HOME="$_t/jdk"
export ANDROID_HOME="$_t/sdk"
export ANDROID_SDK_ROOT="$_t/sdk"
export ANDROID_USER_HOME="$_t/android-home"   # debug.keystore, analytics settings
export GRADLE_USER_HOME="$_t/gradle-home"     # wrapper distribution + dependency cache
export PATH="$JAVA_HOME/bin:$ANDROID_HOME/platform-tools:$PATH"
unset _t _gallery_android_root
