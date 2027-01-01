#!/usr/bin/env bash
# Checks the layout of the source files, or puts it right with --fix. Blood has no formatter yet, so this covers what a
# machine can judge: no tabs or trailing spaces, line feeds only, and one line feed at the end.
set -euo pipefail
cd "$(dirname "$0")/.."
# Also files that are not in git yet. Generated and vendored files are ignored by git.
git ls-files -z --cached --others --exclude-standard '*.blood' '*.c' '*.sh' '*.py' '*.toml' '*.js' '*.mjs' '*.css' '*.html' '*.md' |
    FIX=${1:-} perl -0 -ne '
        BEGIN { $bad = 0 }
        chomp;
        next unless -f $_ && !-l $_;
        my $name = $_;
        open my $in, "<:raw", $name or die "$name: $!\n";
        my $text = do { local $/; <$in> } // "";
        close $in;
        my $good = $text;
        $good =~ s/\r\n/\n/g;
        $good =~ s/[ \t]+$//mg;
        1 while $name =~ /\.blood$/ && $good =~ s/^( *)\t/$1    /mg;
        $good =~ s/\n*\z/\n/ if $good ne "";
        next if $good eq $text;
        if ($ENV{FIX} eq "--fix") {
            open my $out, ">:raw", $name or die "$name: $!\n";
            print $out $good;
            close $out;
        } else {
            print "$name: tabs, trailing spaces, or the end of the file; `mise run fmt` puts it right\n";
            $bad = 1;
        }
        END { exit $bad }'
