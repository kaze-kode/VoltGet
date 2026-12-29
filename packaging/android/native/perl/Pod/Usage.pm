package Pod::Usage;
# Stand-in for hosts whose perl lacks this core module: only --help uses it.
use strict; use Exporter 'import'; our @EXPORT = ('pod2usage');
sub pod2usage { die "usage text is not available in this build\n" }
1;
