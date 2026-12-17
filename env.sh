# Source this before building:  source ~/workspace/quickshare-android/env.sh
export JAVA_HOME=$HOME/workspace/toolchain/jdk17
export ANDROID_HOME=$HOME/workspace/toolchain/android-sdk
export ANDROID_NDK_HOME=$ANDROID_HOME/ndk
export RUSTUP_HOME=$HOME/workspace/toolchain/rustup
export CARGO_HOME=$HOME/workspace/toolchain/cargo
export PATH=$JAVA_HOME/bin:$CARGO_HOME/bin:$HOME/workspace/toolchain/gradle-8.7/bin:$HOME/workspace/toolchain/protoc/bin:$ANDROID_HOME/platform-tools:$PATH
export PROTOC=$HOME/workspace/toolchain/protoc/bin/protoc
# Gradle needs the egress proxy for Maven/Google repos (Java does not read env proxies)
if [ -n "$https_proxy" ]; then
  _p=$(python3 -c "import os,urllib.parse;u=urllib.parse.urlparse(os.environ['https_proxy']);print(u.hostname,u.port,urllib.parse.unquote(u.username or ''),urllib.parse.unquote(u.password or ''))")
  set -- $_p
  export GRADLE_OPTS="-Dhttp.proxyHost=$1 -Dhttp.proxyPort=$2 -Dhttps.proxyHost=$1 -Dhttps.proxyPort=$2 -Dhttp.proxyUser=$3 -Dhttp.proxyPassword=$4 -Dhttps.proxyUser=$3 -Dhttps.proxyPassword=$4"
fi
