#!/bin/sh
# Создаёт тестовые звуки. Нужен ffmpeg. Запуск: sh tests/make-fixtures.sh
cd "$(dirname "$0")/fixtures" || exit 1
SRC="aevalsrc=0.3*sin(2*PI*t*if(lt(t\,2)\,440\,1320)):s=48000:d=4"
gen() { ffmpeg -v error -y -f lavfi -i "$SRC" "$@"; }
gen -ac 2 -ar 44100 -b:a 192k tone.mp3
gen -ac 2 -ar 44100 -b:a 128k -write_xing 0 -id3v2_version 0 tone-noxing.mp3
gen -ac 1 -q:a 4 tone-vbr.mp3
gen -ac 2 -ar 44100 tone.wav
gen -ac 2 -c:a pcm_s24le tone24.wav
gen -ac 1 -ar 96000 -c:a pcm_f32le tone-f32.wav
gen -ac 2 tone.flac
gen -ac 2 -ar 44100 -b:a 160k tone.m4a
gen -ac 2 -c:a alac tone-alac.m4a
gen -ac 2 -ar 22050 tone-22k.m4a
gen -ac 2 -c:a libvorbis tone.ogg
gen -ac 2 -c:a libopus tone-opus.ogg
gen -af "pan=5.1|c0=c0|c1=c0|c2=c0|c3=c0|c4=c0|c5=c0" tone-51.wav
head -c 20000 /dev/urandom > garbage.mp3
: > empty.wav
