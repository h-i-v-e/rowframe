#!/usr/bin/env perl
# Generate the offline Rust tables from a pristine PostgreSQL source tree.
use strict;
use warnings FATAL => 'all';
use Cwd qw(abs_path);
use Digest::SHA qw(sha256_hex);
use FindBin qw($Bin);
use Getopt::Long qw(GetOptions);

my $check;
GetOptions('check' => \$check) && @ARGV == 1
    or die "Usage: $0 [--check] /path/to/postgresql-18.0\n";
my $root = abs_path($ARGV[0]);
my $backend = "$root/src/backend/catalog";
my $include = "$root/src/include/catalog";
my @catalogs = qw(aggregate cast operator proc range type);

sub read_file {
    my ($path) = @_;
    open my $file, '<:raw', $path or die "$path: $!\n";
    local $/;
    return scalar <$file>;
}

# Catalog.pm evaluates the .dat files as Perl. Check every input before loading it.
my @sources = ("$backend/Catalog.pm", "$backend/system_functions.sql",
    (map { "$include/pg_$_.dat" } @catalogs), "$root/COPYRIGHT");
my $digest = sha256_hex(join '', map { sha256_hex(read_file($_)) } @sources);
die "Expected PostgreSQL REL_18_0 sources, got SHA-256 $digest\n"
    unless $digest eq '480f56e26e2a6ae2e58f9ab7f732e8669c7fae1bc759820a20d231101a74cc30';
require "$backend/Catalog.pm";

sub rows {
    my ($table) = @_;
    return @{Catalog::ParseData("$include/pg_$table.dat", [])};
}

sub write_table {
    my ($path, $data) = @_;
    $path = "$Bin/../$path";
    return if -f $path && read_file($path) eq $data;
    die "$path is out of date\n" if $check;
    open my $file, '>:raw', $path or die "$path: $!\n";
    print $file $data;
    close $file or die "$path: $!\n";
}

sub quoted {
    my ($value) = @_;
    $value =~ s/([\\"])/\\$1/g;
    return qq{"$value"};
}

sub optional {
    my ($value) = @_;
    return defined $value ? 'Some(' . quoted($value) . ')' : 'None';
}

sub inputs {
    return '&[' . join(', ', map { 'Builtin(' . quoted($_) . ')' } @_) . ']';
}

sub array_values {
    my ($values) = @_;
    return () unless defined $values;
    $values =~ /^\{([\w, ]+)\}$/ or die "Unsupported catalog array: $values\n";
    return split /,\s*/, $1;
}

# initdb replaces pg_proc stubs with these SQL definitions. Match the entire
# input type list so a default or parameter name never leaks to another overload.
sub sql_defaults {
    my $sql = read_file("$backend/system_functions.sql");
    my %aliases = ('double precision' => 'float8', boolean => 'bool',
        integer => 'int4', int => 'int4', 'text[]' => '_text');
    my %defaults;
    my $remaining = () = $sql =~ /\bDEFAULT\b/g;
    while ($sql =~ /CREATE OR REPLACE FUNCTION\s+"?(\w+)"?\s*\((.*?)\)\s*RETURNS\b/sg) {
        my ($name, $params) = ($1, $2);
        next unless $params =~ /\bDEFAULT\b/;
        my (@types, @names);
        my $count = 0;
        for my $arg (split /,/, $params) {
            next if $arg =~ /^\s*OUT\s/;
            $arg =~ s/^\s*(?:(?:IN|VARIADIC)\s+)?//;
            $count++ if $arg =~ s/\s+DEFAULT\s+.*//;
            $arg =~ s/\s+$//;
            $arg =~ /^(?:(\w+)\s+)?(double precision|\w+(?:\[\])?)$/
                or die "Unsupported argument in $name: $arg\n";
            push @names, $1 if defined $1;
            push @types, $aliases{$2} // $2;
        }
        $remaining -= $count;
        $defaults{"$name(@types)"} = [$count, \@names];
    }
    die "Unparsed DEFAULT clauses\n" if $remaining;
    return %defaults;
}

sub argument_details {
    my ($row, $defaults) = @_;
    my ($name, $args) = @$row{qw(proname proargtypes)};
    my @extra;
    my @names = array_values($row->{proargnames});
    my @modes = array_values($row->{proargmodes});
    my @all = array_values($row->{proallargtypes});
    my (@in, @out);
    for my $i (0 .. $#names) {
        my $mode = $modes[$i] // 'i';
        push @in, $names[$i] if $mode =~ /^[ibv]$/;
        push @out, '(' . quoted($names[$i]) . ', ' . quoted($all[$i]) . ')'
            if $mode =~ /^[obt]$/;
    }
    if ($defaults) {
        push @extra, "default_count: $defaults->[0]";
        @in = @{$defaults->[1]};
    }
    die "Invalid argument names for $name($args)\n" if @in && @in != $row->{pronargs};
    push @extra, 'named_args: &[' . join(', ', map { quoted($_) } @in) . ']' if @in;
    push @extra, 'output_columns: &[' . join(', ', @out) . ']' if @out;
    push @extra, 'variadic: ' . optional($row->{provariadic}) if $row->{provariadic};
    return @extra;
}

sub function_rows {
    my %defaults = sql_defaults();
    my %aggregates = map { $_->{aggfnoid} => $_ } rows('aggregate');
    my %kinds = (f => 'Regular', s => 'SetReturning', a => 'Aggregate',
        w => 'Window', o => 'Ordered', h => 'Hypothetical');
    my %functions;
    for my $row (rows('proc')) {
        my ($name, $args, $result) = @$row{qw(proname proargtypes prorettype)};
        # These inputs are only usable by PostgreSQL internals.
        next if $args =~ /\b(?:internal|cstring)\b/;
        my @args = split ' ', $args;
        my $kind = $row->{prokind} // 'f';
        my @extra;
        if ($kind eq 'a') {
            my $key = $name . '(' . join(',', @args) . ')';
            my $agg = $aggregates{$key} // $aggregates{$name}
                or die "Unknown aggregate $key\n";
            $kind = $agg->{aggkind} // 'a';
            push @extra, "direct_args: $agg->{aggnumdirectargs}" if $agg->{aggnumdirectargs};
        }
        $kind = 's' if ($row->{proretset} // 'f') eq 't';
        my $rust_kind = $kinds{$kind} // die "Unknown function kind $kind\n";
        push @extra, argument_details($row, delete $defaults{"$name($args)"});
        my $details = @extra ? '&Details { ' . join(', ', @extra) . ', ..EMPTY }' : '&EMPTY';
        my $signature = join(', ', inputs(@args), quoted($result), $rust_kind, $details);
        die "Duplicate function $name($args)\n" if exists $functions{$name}{$args};
        $functions{$name}{$args} = "signature($signature)";
    }
    die "Unmatched SQL definitions: " . join(', ', keys %defaults) if %defaults;
    return \%functions;
}

sub operator_rows {
    my %operators;
    for my $row (rows('operator')) {
        my @args = grep { $_ ne '0' } @$row{qw(oprleft oprright)};
        die "Duplicate operator $row->{oprname}(@args)\n" if exists $operators{$row->{oprname}}{"@args"};
        $operators{$row->{oprname}}{"@args"} =
            '(' . inputs(@args) . ', ' . quoted($row->{oprresult}) . ')';
    }
    return \%operators;
}

sub grouped_table {
    my ($name, $type, $groups) = @_;
    my $data = "static $name: &[(&str, &[$type])] = &[\n";
    for my $key (sort keys %$groups) {
        my $group = $groups->{$key};
        my @items = map { $group->{$_} } sort keys %$group;
        my $body = @items == 1 ? $items[0] : "\n        " . join(",\n        ", @items) . ",\n    ";
        $data .= '    (' . quoted($key) . ", &[$body]),\n";
    }
    return "$data];\n";
}

sub casts {
    my %contexts = (i => 'Implicit', a => 'Assignment', e => 'Explicit');
    my @casts;
    for my $row (rows('cast')) {
        my $context = $contexts{$row->{castcontext}} // die "Unknown cast context\n";
        my $binary = $row->{castmethod} eq 'b' ? 'true' : 'false';
        my $key = join(', ', map { quoted($_) } @$row{qw(castsource casttarget)});
        push @casts, "    (($key), (Coercion::$context, $binary)),\n";
    }
    return "static CASTS: &[Cast] = &[\n" . join('', sort @casts) . "];\n";
}

sub ranges {
    my @ranges;
    for my $row (rows('range')) {
        my ($range, $subtype, $multi) = map { quoted($_) } @$row{qw(rngtypid rngsubtype rngmultitypid)};
        push @ranges, "    Range { range: $range, subtype: $subtype, multirange: $multi },\n";
    }
    return "static RANGES: &[Range] = &[\n" . join('', sort @ranges) . "];\n";
}

sub types {
    my @types;
    for my $row (rows('type')) {
        my $name = quoted($row->{typname});
        my $category = $row->{typcategory} // 'A'; # Catalog.pm expands generated array types.
        my $preferred = ($row->{typispreferred} // 'f') eq 't' ? 'true' : 'false';
        my $pseudo = ($row->{typtype} // 'b') eq 'p' ? 'true' : 'false';
        my $array = optional($row->{typarray});
        # Raw subscripting on e.g. point does not make it an SQL array.
        my $element = optional($row->{autogenerated} || ($row->{typsubscript} // '') eq 'array_subscript_handler'
            ? $row->{typelem} : undef);
        push @types, "    PgType { name: $name, category: b'$category', preferred: $preferred, pseudo: $pseudo, array: $array, element: $element },\n";
    }
    return "static TYPES: &[PgType] = &[\n" . join('', sort @types) . "];\n";
}

my $header = "// Generated by tools/generate-postgres-catalog.pl from PostgreSQL REL_18_0.\n"
    . "// See src/query/postgres/catalog/COPYRIGHT. Do not edit by hand.\n\n";
my $catalog = join("\n", grouped_table('FUNCTIONS', 'Signature', function_rows()),
    grouped_table('OPERATORS', 'Operator', operator_rows()), casts(), ranges());
write_table('src/query/postgres/catalog/builtins.rs', $header . $catalog);
write_table('src/postgres/types/builtins.rs', $header . types());
write_table('src/query/postgres/catalog/COPYRIGHT', read_file("$root/COPYRIGHT"));
