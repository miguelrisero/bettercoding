#!/bin/sh
case "$1" in
    --version) printf '1.5.23\n' ;;
    models) printf 'fixture-model\tFixture\n' ;;
    --model)
        [ "$#" -eq 4 ] && [ "$2" = fixture-model ] &&
            [ "$3" = --conversation ] && [ -n "$4" ]
        ;;
    *) exit 7 ;;
esac
