/* glibc >= 2.38 headers redirect strtol/sscanf & co. to __isoc23_* names, which musl does not
 * have. The arm64 musl build of v2node-core-rs compiles its C deps (aws-lc) with the glibc cross
 * gcc, so map those names back to musl's functions. No headers on purpose (no redirects here). */
typedef __builtin_va_list va_list;
long strtol(const char *, char **, int);
long long strtoll(const char *, char **, int);
unsigned long strtoul(const char *, char **, int);
unsigned long long strtoull(const char *, char **, int);
int vsscanf(const char *, const char *, va_list);
long __isoc23_strtol(const char *s, char **e, int b) { return strtol(s, e, b); }
long long __isoc23_strtoll(const char *s, char **e, int b) { return strtoll(s, e, b); }
unsigned long __isoc23_strtoul(const char *s, char **e, int b) { return strtoul(s, e, b); }
unsigned long long __isoc23_strtoull(const char *s, char **e, int b) { return strtoull(s, e, b); }
int __isoc23_sscanf(const char *s, const char *f, ...) {
    va_list ap;
    __builtin_va_start(ap, f);
    int r = vsscanf(s, f, ap);
    __builtin_va_end(ap);
    return r;
}
