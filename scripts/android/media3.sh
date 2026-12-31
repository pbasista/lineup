# Sourced after downloads.sh and JDK selection. Do not glob local JARs into the APK.
lineup_aar_classes() (
    local url=$1 digest=$2 classes=$3 archived tmp
    local jar_path=$LINEUP_ANDROID_CACHE/jars/${classes#*:}.jar
    if [[ -f $jar_path ]] && lineup_match_digest "$jar_path" "$classes"; then
        printf '%s\n' "$jar_path"
        exit
    fi
    archived=$(lineup_fetch "$url" "$digest" 8388608) || exit
    umask 077
    mkdir -p -- "${jar_path%/*}" || exit
    tmp=$(mktemp -d "${jar_path%/*}/.extract.XXXXXXXX") || exit
    trap 'rm -rf -- "$tmp"' EXIT
    (cd -- "$tmp" && jar xf "$archived" classes.jar) || exit
    lineup_match_digest "$tmp/classes.jar" "$classes" || lineup_die "Unexpected classes.jar in $url"
    mv -fT -- "$tmp/classes.jar" "$jar_path" || exit
    printf '%s\n' "$jar_path"
)

lineup_media3() {
    local google=https://dl.google.com/dl/android/maven2/androidx
    local maven=https://repo.maven.apache.org/maven2/com/google/guava
    local repository path archive classes url jar_path
    media3_jars=()
    media3_classpath=$platform
    while read -r repository path archive classes; do
        case $repository in
            google) url=$google/$path ;;
            maven) url=$maven/$path ;;
        esac
        if [[ -n $classes ]]; then
            jar_path=$(lineup_aar_classes "$url" "sha256:$archive" "sha256:$classes") || exit
        else
            jar_path=$(lineup_fetch "$url" "sha256:$archive" 8388608) || exit
        fi
        if [[ $path == media3/media3-exoplayer-rtsp/* ]]; then
            media3_rtsp_index=${#media3_jars[@]}
        fi
        media3_jars+=("$jar_path")
        media3_classpath+=:$jar_path
    done <<'MEDIA3'
google media3/media3-common/1.6.1/media3-common-1.6.1.aar e92ea840d61c60154c28a8ec7003dbd569cd0e570792085bd175125728dccdaf 0626f8a02a5d6939cb030cfb412b54fd9b29129b87d51d6276cce806a3ead454
google media3/media3-container/1.6.1/media3-container-1.6.1.aar 6b0b1e38875c2f2ac4efb3dcc02bb03bd031f4fe6763b624a4db66ac34338b36 ed81cf37649eb2f01d35e58533d18d9954028b0d7e7ce4b3a02f948eb2a023c9
google media3/media3-exoplayer/1.6.1/media3-exoplayer-1.6.1.aar 5310778771e37b0c26b418de72e1cd04f676125b82db22fb6054343277cf4263 4bc50071e2e83cf30d0224e69b7b6797535b663a5712297b5a510a7452434dbe
google media3/media3-exoplayer-hls/1.6.1/media3-exoplayer-hls-1.6.1.aar cea9f827c5216d6e31d542bf39f6d21493a7b76cb0dcea85823a4f06cfa99881 a87e3d6433faa183145094943e174dcc2bbda79f5d94213b60bd0f89214efac2
google media3/media3-exoplayer-rtsp/1.6.1/media3-exoplayer-rtsp-1.6.1.aar f79208acd7c5e9098dd450f15531c984da3ac6b22405b930a0e8635c53f9defd a2b647dcc6e1dbf49a2ffec394fbf12ef121fde0ceb17a774cb86804648cc7a5
google media3/media3-extractor/1.6.1/media3-extractor-1.6.1.aar eb882e90cfb0f3435fbbefafc69faff164dcf11b4c353d776443add90ac258b8 75dffbc1875497699510d5625107a0db607e5294ac7400c03e2654e60bbce2f1
google media3/media3-datasource/1.6.1/media3-datasource-1.6.1.aar 440195cd5ebca949f5e9a6a67341471a9b376ea8cccb95d990f126d462390603 b043ac737aa601c6eb6ea79701324ca73ef57672785293b192323700d8dbc8f3
google media3/media3-decoder/1.6.1/media3-decoder-1.6.1.aar c4bbb24cd4b73ec2f03b748f57d843fae619fb28be8b689a407532a7477c26bf 8e752b1be930bedc329950ff0399be734baede3abd22d8765e54913789fa7e28
google media3/media3-database/1.6.1/media3-database-1.6.1.aar 13bf4ccce6bc9e8ef8e04a62e90fa6c1589b89bee8633f0db9f61ae2c23f6ef6 d4b0509ee93605d4d43da2d458e78bbf728f865dbcd00aa2a726f4daf91d5da2
google core/core/1.8.0/core-1.8.0.aar 48c64a15ec3eb11bfb33339e5ceb70ec7f821bd2dfa2eb8675ebd5353317e792 104b4e98655c03dfc1a80fef663953a6fbe778c67c9a52a4bdda324537ab048d
google exifinterface/exifinterface/1.3.6/exifinterface-1.3.6.aar 1804105e9e05fdd8f760413bad5de498c381aa329f4f9d94c851bc891ac654c6 074b42b244b390d5f18dc5f75e5d154ee67fb0c5f9626ea06b805b2acf6e1da7
google annotation/annotation-jvm/1.6.0/annotation-jvm-1.6.0.jar 60b10b5ef5769b79570172e015b8159405c92f034ba88b9391a977589c9deb4e
google collection/collection/1.2.0/collection-1.2.0.jar 16d77e8c443fa55fe9a6074d00445d520ca5c9f913cefdbf4828356255214e42
maven guava/33.3.1-android/guava-33.3.1-android.jar 2c3e41d1b380f2044d257947a3aa82dabf3ae4b978622745254aa18b6cf89ab0
maven failureaccess/1.0.2/failureaccess-1.0.2.jar 8a8f81cf9b359e3f6dfa691a1e776985c061ef2f223c9b2c80753e1b458e8064
MEDIA3
}

lineup_build_rtsp_overlay() (
    local target=$1 original=$2 sources annotations tmp
    local overlay=$lineup_android_scripts/../../android/rtsp
    local package=androidx/media3/exoplayer/rtsp
    local members=(
        "$package"/{MediaDescription,RtpPacket,RtpPacketReorderingQueue,RtpPayloadFormat,RtspMediaTrack}.java
        "$package/reader/"{DefaultRtpPayloadReaderFactory,RtpAacReader}.java
    )
    sources=$(lineup_fetch \
        https://dl.google.com/dl/android/maven2/androidx/media3/media3-exoplayer-rtsp/1.6.1/media3-exoplayer-rtsp-1.6.1-sources.jar \
        sha256:4ad88ba4d0177e790cfcfce5ca9fe6c79f991171dcc5d8a604f4b690678551a4 1048576) || exit
    annotations=$(lineup_fetch \
        https://repo.maven.apache.org/maven2/com/google/errorprone/error_prone_annotations/2.28.0/error_prone_annotations-2.28.0.jar \
        sha256:f3fc8a3a0a4020706a373b00e7f57c2512dd26d1f83d28c7d38768f8682b231e 1048576) || exit
    tmp=$(mktemp -d "${target%/*}/.rtsp.XXXXXXXX") || exit
    trap 'rm -rf -- "$tmp"' EXIT
    (
        cd -- "$tmp" || exit
        jar xf "$sources" "${members[@]}" || exit
        patch --batch --forward --fuzz=0 -p1 < "$overlay/media3-1.6.1.patch" || exit
        mkdir classes || exit
        javac --release 8 -proc:none -cp "$media3_classpath:$annotations" -d classes \
            "${members[@]}" "$overlay"/*.java || exit
        cp -- "$original" media3-rtsp.jar || exit
        jar uf media3-rtsp.jar -C classes androidx
    ) || exit
    mv -fT -- "$tmp/media3-rtsp.jar" "$target"
)

# Only the TV app needs the camera compatibility overlay; keep the disposable probe upstream.
lineup_rtsp_overlay() {
    local target=$1 original=${media3_jars[media3_rtsp_index]}
    lineup_build_rtsp_overlay "$target" "$original" || return
    media3_jars[media3_rtsp_index]=$target
    media3_classpath=$platform:$(IFS=:; printf '%s' "${media3_jars[*]}")
}
