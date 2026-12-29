package IPC::Cmd;
# Stand-in for hosts whose perl lacks the core modules IPC::Cmd itself loads
# (Git for Windows). OpenSSL's Configure uses `can_run` and nothing else.
use strict; use Exporter 'import'; our @EXPORT_OK = ('can_run');
sub can_run {
    my ($cmd) = @_;
    for my $p ($cmd =~ m{/} ? ('') : map { "$_/" } split /:/, $ENV{PATH}) {
        for my $x ("$p$cmd", "$p$cmd.exe") { return $x if -f $x && -x _ }
    }
    return;
}
1;
