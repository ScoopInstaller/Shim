// SPDX-License-Identifier: MIT
// Scoop shim - C++20 implementation

#pragma comment(lib, "SHELL32.LIB")

#include <windows.h>
#include <shellapi.h>

#include <array>
#include <cstddef>
#include <cwchar>
#include <memory>
#include <span>
#include <optional>
#include <string>
#include <string_view>
#include <vector>

#ifndef ERROR_ELEVATION_REQUIRED
#define ERROR_ELEVATION_REQUIRED 740
#endif

#ifndef PROC_THREAD_ATTRIBUTE_JOB_LIST
#define PROC_THREAD_ATTRIBUTE_JOB_LIST 0x0002000D
#endif

using namespace std::string_view_literals;

BOOL WINAPI CtrlHandler(DWORD ctrlType) noexcept
{
    switch (ctrlType)
    {
    case CTRL_C_EVENT:
    case CTRL_BREAK_EVENT:
    case CTRL_CLOSE_EVENT:
    case CTRL_LOGOFF_EVENT:
    case CTRL_SHUTDOWN_EVENT:
        return TRUE;
    default:
        return FALSE;
    }
}

namespace {

constexpr std::wstring_view c_dirPlaceholder = L"%~dp0"sv;
constexpr std::wstring_view c_shimDirPlaceholder = L"%~shimdir%"sv;
constexpr std::wstring_view c_pathPrefix = L"path"sv;
constexpr std::wstring_view c_argsPrefix = L"args"sv;
constexpr std::wstring_view c_cwdPrefix = L"cwd"sv;
constexpr std::wstring_view c_workdirPrefix = L"workdir"sv;
constexpr std::wstring_view c_elevatePrefix = L"elevate"sv;
constexpr std::wstring_view c_runasPrefix = L"runas"sv;
constexpr std::wstring_view c_envPrefix = L"env:"sv;
constexpr wchar_t c_keyValueSeparator = L'=';
constexpr const wchar_t* c_shimImpl = L"cpp";
constexpr const wchar_t* c_shimFeatures = SHIM_FEATURES;

// iswspace() drags in the UCRT wide-ctype table (large under static CRT).

[[nodiscard]] constexpr bool IsWS(wchar_t c) noexcept
{
    return c == L' ' || c == L'\t' || c == L'\n' || c == L'\r' || c == L'\v' || c == L'\f' || c == 0x0085 || c == 0x00A0 || c == 0x1680 ||
           (c >= 0x2000 && c <= 0x200A) || c == 0x2028 || c == 0x2029 || c == 0x202F || c == 0x205F || c == 0x3000;
}

struct EnvAssignment
{
    std::wstring name;
    std::wstring value;
    bool isDefault;
};
using EnvAssignmentList = std::vector<EnvAssignment>;

struct HandleDeleter
{
    using pointer = HANDLE;
    void operator()(HANDLE h) const noexcept
    {
        if (h && h != INVALID_HANDLE_VALUE)
        {
            CloseHandle(h);
        }
    }
};
using UniqueHandle = std::unique_ptr<HANDLE, HandleDeleter>;

struct ShimInfo
{
    std::optional<std::wstring> path;
    // The absolute target `path` resolved to; empty when a bare name was not found.
    std::optional<std::wstring> resolved;
    std::vector<std::wstring> args;
    std::optional<std::wstring> cwd;
    EnvAssignmentList env;
    bool elevate = false;
};

struct ProcessResult
{
    UniqueHandle process;
    UniqueHandle thread;
};

// WriteConsoleW fails on redirected handles, so route by file type; stdio deliberately, see RATIONALE.md.
inline void WriteToHandle(HANDLE h, const wchar_t* msg) noexcept
{
    if (h == nullptr || h == INVALID_HANDLE_VALUE)
    {
        return;
    }

    const size_t len = wcslen(msg);
    if (GetFileType(h) == FILE_TYPE_CHAR)
    {
        DWORD written;
        WriteConsoleW(h, msg, static_cast<DWORD>(len), &written, nullptr);
        return;
    }

    // Segmented through a stack buffer: the error channel must not allocate or truncate.
    std::array<char, 1024> utf8 {};
    constexpr size_t chunkChars = utf8.size() / 4;
    for (size_t off = 0; off < len;)
    {
        size_t count = (len - off < chunkChars) ? len - off : chunkChars;
        // Never split a surrogate pair across segments: half of one converts to '?'.
        if (off + count < len && msg[off + count - 1] >= 0xD800 && msg[off + count - 1] <= 0xDBFF)
            --count;

        const int cb = WideCharToMultiByte(CP_UTF8, 0, msg + off, static_cast<int>(count), utf8.data(), static_cast<int>(utf8.size()), nullptr, nullptr);
        if (cb <= 0)
            return;

        DWORD written;
        WriteFile(h, utf8.data(), static_cast<DWORD>(cb), &written, nullptr);
        off += count;
    }
}

inline void WriteErrorW(const wchar_t* msg) noexcept { WriteToHandle(GetStdHandle(STD_ERROR_HANDLE), msg); }

inline void WriteInfoW(const wchar_t* msg) noexcept { WriteToHandle(GetStdHandle(STD_OUTPUT_HANDLE), msg); }

inline void WriteErrorSys(DWORD err)
{
    wchar_t num[11] {};
    DWORD v = err;
    int i = 10;
    do
    {
        num[--i] = static_cast<wchar_t>(L'0' + v % 10);
        v /= 10;
    } while (v && i > 0);
    WriteErrorW(L" (error ");
    WriteErrorW(num + i);
    WriteErrorW(L": ");

    wchar_t buf[256];
    DWORD n = FormatMessageW(
        FORMAT_MESSAGE_FROM_SYSTEM | FORMAT_MESSAGE_IGNORE_INSERTS | FORMAT_MESSAGE_MAX_WIDTH_MASK,
        nullptr,
        err,
        0,
        buf,
        static_cast<DWORD>(sizeof(buf) / sizeof(buf[0])),
        nullptr);
    if (n != 0)
    {
        while (n > 0 && IsWS(buf[n - 1]))
            --n;
        buf[n] = L'\0';
        WriteErrorW(buf);
    }
    WriteErrorW(L").\n");
}

[[nodiscard]] bool IsGuiSubsystem() noexcept;

// GUI/redirected launches can yield null or INVALID_HANDLE_VALUE std handles.
// Console policy lives in wmain; a detached GUI shim has no console, so the opens below fail.
inline void EnsureStandardHandles(STARTUPINFOW& si) noexcept
{
    // Handles must be inheritable or the child never receives them.
    SECURITY_ATTRIBUTES sa {sizeof(SECURITY_ATTRIBUTES), nullptr, TRUE};

    // GetStartupInfoW reports 0 std handles unless the creator set STARTF_USESTDHANDLES; a fresh CONOUT$ handle is not equivalent to the console's.
    auto seed = [](HANDLE& h, DWORD which) noexcept {
        if (h == nullptr || h == INVALID_HANDLE_VALUE)
        {
            HANDLE real = GetStdHandle(which);
            if (real != nullptr && real != INVALID_HANDLE_VALUE)
            {
                h = real;
            }
        }
    };
    seed(si.hStdInput, STD_INPUT_HANDLE);
    seed(si.hStdOutput, STD_OUTPUT_HANDLE);
    seed(si.hStdError, STD_ERROR_HANDLE);

    bool replaced = false;
    auto ensure = [&](HANDLE& h, const wchar_t* name, DWORD access, DWORD share) noexcept {
        if (h == nullptr || h == INVALID_HANDLE_VALUE)
        {
            h = CreateFileW(name, access, share, &sa, OPEN_EXISTING, 0, nullptr);
            if (h == INVALID_HANDLE_VALUE) [[unlikely]]
            {
                h = nullptr;
            }
            else
            {
                replaced = true;
            }
        }
    };
    ensure(si.hStdInput, L"CONIN$", GENERIC_READ, FILE_SHARE_READ);
    ensure(si.hStdOutput, L"CONOUT$", GENERIC_WRITE, FILE_SHARE_WRITE);
    ensure(si.hStdError, L"CONOUT$", GENERIC_WRITE, FILE_SHARE_WRITE);

    if (replaced)
    {
        si.dwFlags |= STARTF_USESTDHANDLES;
    }

    // Handles are intentionally never closed: they live for the process lifetime.
}

inline void ReportShimFileError(const wchar_t* action, const wchar_t* file, DWORD err)
{
    std::wstring msg = L"Shim: ";
    msg += action;
    msg += L": '";
    msg += file;
    msg += L"'";
    WriteErrorW(msg.c_str());
    WriteErrorSys(err);
}

[[nodiscard]] constexpr std::wstring_view GetDirectory(std::wstring_view exe) noexcept
{
    if (auto pos = exe.find_last_of(L"\\/"); pos != std::wstring_view::npos)
    {
        return exe.substr(0, pos);
    }
    return exe;
}

[[nodiscard]] std::wstring_view TrimTrailingWhitespace(std::wstring_view sv) noexcept
{
    while (!sv.empty() && IsWS(sv.back()))
        sv.remove_suffix(1);
    return sv;
}

[[nodiscard]] bool IEquals(std::wstring_view a, std::wstring_view b) noexcept
{
    return a.size() == b.size() && CompareStringOrdinal(a.data(), static_cast<int>(a.size()), b.data(), static_cast<int>(b.size()), TRUE) == CSTR_EQUAL;
}

void StripPrefixIgnoreCase(std::wstring_view& name, std::wstring_view prefix) noexcept
{
    if (name.size() < prefix.size())
        return;

    const int n = static_cast<int>(prefix.size());
    if (CompareStringOrdinal(name.data(), n, prefix.data(), n, TRUE) == CSTR_EQUAL)
        name.remove_prefix(prefix.size());
}

// ASCII A-Z/a-z fold only: CompareStringOrdinal also folds characters like U+017F long s.
[[nodiscard]] bool IAsciiPrefix(std::wstring_view s, std::wstring_view lowerToken) noexcept
{
    if (s.size() < lowerToken.size())
        return false;
    for (size_t i = 0; i < lowerToken.size(); ++i)
    {
        wchar_t c = s[i];
        if (c >= L'A' && c <= L'Z')
            c += 32;
        if (c != lowerToken[i])
            return false;
    }
    return true;
}

// %~dp0 in batch always includes trailing backslash
[[nodiscard]] std::wstring WithTrailingSeparator(std::wstring_view dir)
{
    std::wstring result(dir);
    if (result.empty() || (result.back() != L'\\' && result.back() != L'/'))
    {
        result += L'\\';
    }
    return result;
}

// shimDir empty disables %~shimdir% expansion, leaving only %~dp0.
void NormalizeArgsInPlace(std::wstring& args, std::wstring_view curDir, std::wstring_view shimDir = {})
{
    size_t pos = 0;
    while ((pos = args.find(L'%', pos)) != std::wstring::npos)
    {
        const std::wstring_view rest(args.data() + pos, args.size() - pos);
        std::wstring_view token;
        std::wstring_view dir;
        if (IAsciiPrefix(rest, c_dirPlaceholder))
        {
            token = c_dirPlaceholder;
            dir = curDir;
        }
        else if (!shimDir.empty() && IAsciiPrefix(rest, c_shimDirPlaceholder))
        {
            token = c_shimDirPlaceholder;
            dir = shimDir;
        }
        else
        {
            pos += 1;
            continue;
        }

        const std::wstring replacement = WithTrailingSeparator(dir);
        args.replace(pos, token.size(), replacement);
        pos += replacement.size();
    }
}

// Windows CreateProcessW argument quoting rules.
[[nodiscard]] std::wstring QuoteArg(std::wstring_view arg)
{
    if (arg.empty())
        return L"\"\"";

    bool needsQuoting = false;
    for (wchar_t c : arg)
    {
        if (c == L' ' || c == L'\t' || c == L'"')
        {
            needsQuoting = true;
            break;
        }
    }

    if (!needsQuoting)
        return std::wstring(arg);

    std::wstring result;
    result.reserve(arg.size() + 8);
    result += L'"';

    size_t i = 0;
    while (i < arg.size())
    {
        if (arg[i] == L'\\')
        {
            size_t bsStart = i;
            while (i < arg.size() && arg[i] == L'\\')
                ++i;

            if (i == arg.size())
            {
                result.append((i - bsStart) * 2, L'\\');
            }
            else if (arg[i] == L'"')
            {
                result.append((i - bsStart) * 2 + 1, L'\\');
                result += L'"';
                ++i;
            }
            else
            {
                result.append(i - bsStart, L'\\');
            }
        }
        else if (arg[i] == L'"')
        {
            result += L"\\\"";
            ++i;
        }
        else
        {
            result += arg[i];
            ++i;
        }
    }

    result += L'"';
    return result;
}

[[nodiscard]] std::wstring JoinQuoted(const std::vector<std::wstring>& parts, const std::wstring_view prefix)
{
    std::wstring out(prefix);
    for (size_t i = 0; i < parts.size(); ++i)
    {
        if (i > 0 || !prefix.empty())
            out += L' ';
        out += QuoteArg(parts[i]);
    }
    return out;
}

[[nodiscard]] std::wstring BuildCommandLine(const std::wstring& exePath, const std::vector<std::wstring>& args) { return JoinQuoted(args, QuoteArg(exePath)); }

[[nodiscard]] std::wstring BuildParams(const std::vector<std::wstring>& args) { return JoinQuoted(args, {}); }

[[nodiscard]] bool IsGuiSubsystem() noexcept
{
    HMODULE hModule = GetModuleHandleW(nullptr);
    if (!hModule) [[unlikely]]
    {
        return false;
    }

    const auto* dosHeader = reinterpret_cast<const IMAGE_DOS_HEADER*>(hModule);
    if (dosHeader->e_magic != IMAGE_DOS_SIGNATURE) [[unlikely]]
    {
        return false;
    }

    // PE headers live in the first page, so an e_lfanew outside it is a bogus offset.
    if (dosHeader->e_lfanew <= 0 || dosHeader->e_lfanew >= 0x1000) [[unlikely]]
    {
        return false;
    }

    const auto* ntHeaders = reinterpret_cast<const IMAGE_NT_HEADERS*>(reinterpret_cast<const BYTE*>(hModule) + dosHeader->e_lfanew);
    if (ntHeaders->Signature != IMAGE_NT_SIGNATURE) [[unlikely]]
    {
        return false;
    }

    return ntHeaders->OptionalHeader.Subsystem == IMAGE_SUBSYSTEM_WINDOWS_GUI;
}

[[nodiscard]] bool ParseBool(std::wstring_view value) noexcept { return IEquals(value, L"true"sv) || IEquals(value, L"yes"sv) || value == L"1"sv; }

// ExpandEnvironmentStringsW requires null-terminated input; unknown %VAR% stays as-is.
[[nodiscard]] std::wstring ExpandEnvVars(std::wstring_view input)
{
    if (input.empty()) [[unlikely]]
        return {};

    std::wstring inputStr(input);

    auto reportFailure = [&inputStr]() {
        WriteErrorW(L"Shim: Could not expand environment variables in '");
        WriteErrorW(inputStr.c_str());
        WriteErrorW(L"'");
        WriteErrorSys(GetLastError());
    };

    DWORD required = ExpandEnvironmentStringsW(inputStr.c_str(), nullptr, 0);
    if (required == 0) [[unlikely]]
    {
        reportFailure();
        return inputStr;
    }

    std::wstring result(required - 1, L'\0');
    DWORD actual = ExpandEnvironmentStringsW(inputStr.c_str(), result.data(), required);
    if (actual == 0 || actual > required) [[unlikely]]
    {
        reportFailure();
        return inputStr;
    }

    result.resize(actual - 1);
    return result;
}

// Shim quotes are structural markers, not content - strip them to avoid double-quoting later.
[[nodiscard]] std::wstring ExpandAndUnquote(std::wstring_view value)
{
    std::wstring expanded = ExpandEnvVars(value);
    if (expanded.size() >= 2 && expanded.front() == L'"' && expanded.back() == L'"')
    {
        expanded = expanded.substr(1, expanded.size() - 2);
    }
    return expanded;
}

// Fallback after GetFullPathNameW fails: drop the last component, so %~dp0 is a directory.
[[nodiscard]] std::wstring ResolveFailedDir(const std::wstring& toResolve, DWORD err)
{
    WriteErrorW(L"Shim: Could not resolve path '");
    WriteErrorW(toResolve.c_str());
    WriteErrorW(L"'");
    WriteErrorSys(err);

    const size_t sep = toResolve.find_last_of(L"\\/");
    return WithTrailingSeparator(std::wstring_view(toResolve).substr(0, sep));
}

// Returns the directory portion (trailing backslash) of the absolute form of `path`.
struct ResolvedPath
{
    std::wstring path; // empty when the call failed
    DWORD error = 0;
};

/// One growth path per lane: the size is known only after a failed call, and the
/// error is kept for the caller's diagnostic.
[[nodiscard]] ResolvedPath ResolveFullPath(const std::wstring& toResolve)
{
    std::array<wchar_t, MAX_PATH + 2> stack {};
    const DWORD len = GetFullPathNameW(toResolve.c_str(), MAX_PATH, stack.data(), nullptr);
    if (len == 0) [[unlikely]]
        return {{}, GetLastError()};
    if (len < MAX_PATH) [[likely]]
        return {std::wstring(stack.data(), len), 0};

    // Two-call sizing: len is the required buffer size (including the null).
    std::vector<wchar_t> big(len);
    const DWORD len2 = GetFullPathNameW(toResolve.c_str(), len, big.data(), nullptr);
    if (len2 == 0 || len2 >= len) [[unlikely]]
        return {{}, GetLastError()};
    return {std::wstring(big.data(), len2), 0};
}

/// Directory portion with a trailing separator; a value with none yields `\`, as before.
[[nodiscard]] std::wstring DirectoryOf(std::wstring_view fullPath)
{
    if (!fullPath.empty() && (fullPath.back() == L'\\' || fullPath.back() == L'/'))
        return std::wstring(fullPath);

    const size_t sep = fullPath.find_last_of(L"\\/");
    if (sep == std::wstring_view::npos)
        return L"\\";
    return std::wstring(fullPath.substr(0, sep + 1));
}

[[nodiscard]] std::wstring ResolveAgainstBase(std::wstring_view path, std::wstring_view baseDir)
{
    std::wstring toResolve;
    if ((path.size() >= 2 && path[1] == L':') || (!path.empty() && (path[0] == L'\\' || path[0] == L'/')))
    {
        toResolve = path;
    }
    else
    {
        toResolve.reserve(baseDir.size() + 1 + path.size());
        toResolve.append(baseDir);
        toResolve.push_back(L'\\');
        toResolve.append(path);
    }

    const ResolvedPath resolved = ResolveFullPath(toResolve);
    if (resolved.path.empty()) [[unlikely]]
        return ResolveFailedDir(toResolve, resolved.error);
    return DirectoryOf(resolved.path);
}

constexpr DWORD c_invalidFileAttributes = 0xFFFFFFFF;

/// A variable that is absent or empty yields nothing: the shim treats both as unset.
[[nodiscard]] std::optional<std::wstring> EnvValue(const wchar_t* name)
{
    const DWORD required = GetEnvironmentVariableW(name, nullptr, 0);
    if (required == 0)
        return std::nullopt;

    std::wstring value(required, L'\0'); // required includes the terminating null
    const DWORD written = GetEnvironmentVariableW(name, value.data(), required);
    if (written == 0 || written >= required)
        return std::nullopt;
    value.resize(written);
    return value;
}

[[nodiscard]] std::wstring CurrentDirectory()
{
    std::array<wchar_t, MAX_PATH + 2> stack {};
    DWORD len = GetCurrentDirectoryW(static_cast<DWORD>(stack.size()), stack.data());
    if (len == 0)
        return L".";
    if (len < stack.size())
        return std::wstring(stack.data(), len);

    std::wstring big(len + 1, L'\0');
    len = GetCurrentDirectoryW(static_cast<DWORD>(big.size()), big.data());
    if (len == 0 || len >= big.size())
        return L".";
    big.resize(len);
    return big;
}

/// Absolute form of a value with its own separators; an unresolved value passes
/// through so the launch reports the error.
[[nodiscard]] std::wstring AbsolutePathName(const std::wstring& path)
{
    const ResolvedPath resolved = ResolveFullPath(path);
    return resolved.path.empty() ? path : resolved.path;
}

[[nodiscard]] bool IsExistingFile(const std::wstring& path)
{
    const DWORD attrs = GetFileAttributesW(path.c_str());
    return attrs != c_invalidFileAttributes && (attrs & FILE_ATTRIBUTE_DIRECTORY) == 0;
}

[[nodiscard]] std::wstring_view StripWrappingQuotes(std::wstring_view s)
{
    if (s.size() >= 2 && s.front() == L'"' && s.back() == L'"')
        return s.substr(1, s.size() - 2);
    return s;
}

[[nodiscard]] std::optional<std::wstring> FindInDir(const std::wstring& dir, const std::wstring& name, std::span<const std::wstring_view> extensions)
{
    const bool hasSeparator = !dir.empty() && (dir.back() == L'\\' || dir.back() == L'/');
    for (const auto ext : extensions)
    {
        std::wstring candidate = dir;
        if (!hasSeparator)
            candidate.push_back(L'\\');
        candidate += name;
        candidate += ext;
        // Absolute before return: a relative hit would otherwise be re-resolved by
        // CreateProcessW, and %~dp0 would anchor it to the shims directory.
        if (IsExistingFile(candidate))
            return AbsolutePathName(candidate);
    }
    return std::nullopt;
}

/// Resolve `path` the way the shell does: a bare name is searched in the current
/// directory and then PATH. CreateProcessW's own order puts the system directories
/// ahead of PATH, which silently changes the target the caller asked for.
/// Returns nullopt when a bare name is not found; the caller reports that launch failure.
[[nodiscard]] std::optional<std::wstring> ResolveTarget(const std::wstring& path)
{
    if (path.size() >= 2 && path[1] == L':')
        return path;

    if (path.find_first_of(L"\\/") != std::wstring::npos)
        return AbsolutePathName(path);

    // A name that already carries an extension is used as written, as cmd does.
    constexpr std::array<std::wstring_view, 2> c_comThenExe {L".com", L".exe"};
    constexpr std::array<std::wstring_view, 1> c_asWritten {L""};
    const std::span<const std::wstring_view> extensions =
        path.find(L'.') != std::wstring::npos ? std::span<const std::wstring_view> {c_asWritten} : std::span<const std::wstring_view> {c_comThenExe};

    if (!EnvValue(L"NoDefaultCurrentDirectoryInExePath").has_value())
    {
        if (auto hit = FindInDir(CurrentDirectory(), path, extensions))
            return hit;
    }

    if (const auto pathValue = EnvValue(L"PATH"))
    {
        size_t start = 0;
        while (true)
        {
            const size_t sep = pathValue->find(L';', start);
            const size_t end = (sep == std::wstring::npos) ? pathValue->size() : sep;
            const std::wstring_view dir = StripWrappingQuotes(std::wstring_view {*pathValue}.substr(start, end - start));
            if (!dir.empty())
            {
                if (auto hit = FindInDir(std::wstring {dir}, path, extensions))
                    return hit;
            }
            if (sep == std::wstring::npos)
                break;
            start = sep + 1;
        }
    }

    return std::nullopt;
}

enum class LineKind
{
    Blank,
    Field,
    Malformed
};

[[nodiscard]] LineKind ClassifyShimLine(std::wstring_view line, std::pair<std::wstring_view, std::wstring_view>& out) noexcept
{
    auto skipWS = [](std::wstring_view s, size_t start = 0) -> size_t {
        while (start < s.size() && IsWS(s[start]))
            ++start;
        return start;
    };
    auto rskipWS = [](std::wstring_view s) -> size_t {
        size_t i = s.size();
        while (i > 0 && IsWS(s[i - 1]))
            --i;
        return i;
    };

    out = {};
    auto first = skipWS(line);
    if (first >= line.size() || line[first] == L'#' || line[first] == L';')
        return LineKind::Blank;
    if (line.substr(first).starts_with(L"//"))
        return LineKind::Blank;

    auto sepPos = line.find(c_keyValueSeparator);
    if (sepPos == std::wstring_view::npos)
        return LineKind::Malformed;

    const auto nameRaw = line.substr(0, sepPos);
    const auto valueRaw = line.substr(sepPos + 1);

    auto nameStart = skipWS(nameRaw);
    auto nameEnd = rskipWS(nameRaw);
    if (nameStart >= nameEnd)
        return LineKind::Malformed; // "= value" has no key
    auto name = nameRaw.substr(nameStart, nameEnd - nameStart);

    auto valueStart = skipWS(valueRaw);
    out = {name, (valueStart >= valueRaw.size()) ? L""sv : valueRaw.substr(valueStart)};

    return LineKind::Field;
}

[[nodiscard]] std::optional<std::wstring> GetModulePath()
{
    std::vector<wchar_t> filename(MAX_PATH + 2);
    DWORD capacity = static_cast<DWORD>(filename.size());
    DWORD filenameSize = GetModuleFileNameW(nullptr, filename.data(), capacity);

    if (filenameSize == 0) [[unlikely]]
    {
        WriteErrorW(L"Shim: The filename of the program could not be determined");
        WriteErrorSys(GetLastError());
        return std::nullopt;
    }

    // Truncation returns the required size: grow and retry, capped at the path limit.
    constexpr DWORD maxModulePath = 32768;
    while (filenameSize >= capacity && capacity < maxModulePath) [[unlikely]]
    {
        DWORD want = capacity * 4;
        if (want > maxModulePath)
            want = maxModulePath;
        filename.resize(want);
        capacity = want;
        filenameSize = GetModuleFileNameW(nullptr, filename.data(), capacity);
        if (filenameSize == 0) [[unlikely]]
        {
            WriteErrorW(L"Shim: The filename of the program could not be determined");
            WriteErrorSys(GetLastError());
            return std::nullopt;
        }
    }

    if (filenameSize >= capacity) [[unlikely]]
    {
        std::wstring msg = L"Shim: The filename of the program is too long to handle: '";
        msg += std::wstring_view(filename.data(), filenameSize);
        msg += L"'.\n";
        WriteErrorW(msg.c_str());
        return std::nullopt;
    }

    return std::wstring(filename.data(), filenameSize);
}

// Only replace the extension of the file name, not a dot in a parent directory.
[[nodiscard]] std::wstring ShimPathFor(std::wstring_view modulePath)
{
    std::wstring shimPath(modulePath);
    size_t compStart = shimPath.find_last_of(L"\\/");
    compStart = (compStart == std::wstring::npos) ? 0 : compStart + 1;
    const size_t dot = shimPath.rfind(L'.');
    if (dot != std::wstring::npos && dot >= compStart)
        shimPath.replace(dot, std::wstring::npos, L".shim");
    else
        shimPath += L".shim";
    return shimPath;
}

[[nodiscard]] bool TryPrintVersion(int argc, wchar_t* argv[]) noexcept
{
    if (argc > 2 || (argc == 2 && wcscmp(argv[1], L"--version") != 0 && wcscmp(argv[1], L"-v") != 0))
        return false;

    const auto modulePath = GetModulePath();
    if (!modulePath)
        return false;

    const std::wstring shimPath = ShimPathFor(*modulePath);
    const size_t compStart = shimPath.find_last_of(L"\\/");
    const std::wstring_view shimName = std::wstring_view(shimPath).substr(compStart == std::wstring::npos ? 0 : compStart + 1);
    if (!IEquals(shimName, L"shim.shim"sv))
        return false;

    UniqueHandle shimFile(CreateFileW(shimPath.c_str(), GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr));
    if (shimFile.get() != INVALID_HANDLE_VALUE)
        return false;

    const DWORD err = GetLastError();
    if (err != ERROR_FILE_NOT_FOUND && err != ERROR_PATH_NOT_FOUND)
        return false;

    WriteInfoW(L"shim ");
    WriteInfoW(SHIM_VERSION);
    WriteInfoW(L" (");
    WriteInfoW(c_shimImpl);
    WriteInfoW(L")\nFeatures: ");
    WriteInfoW(c_shimFeatures);
    WriteInfoW(L"\n");
    return true;
}

[[nodiscard]] ShimInfo GetShimInfo()
{
    const auto modulePath = GetModulePath();
    if (!modulePath)
        return {};

    const std::wstring shimPath = ShimPathFor(*modulePath);
    std::vector<wchar_t> filename(shimPath.begin(), shimPath.end());
    filename.push_back(L'\0');
    DWORD filenameSize = static_cast<DWORD>(shimPath.size());

    // Raw ReadFile instead of stdio: the CRT's FILE machinery and ccs=UTF-8 decoder
    // are dead weight under a static CRT, and _wfopen_s reports errno instead of a
    // usable Win32 error code.
    UniqueHandle shimFile(CreateFileW(filename.data(), GENERIC_READ, FILE_SHARE_READ, nullptr, OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, nullptr));
    if (!shimFile || shimFile.get() == INVALID_HANDLE_VALUE) [[unlikely]]
    {
        ReportShimFileError(L"Cannot open shim file for read", filename.data(), GetLastError());
        return {};
    }

    // GetFileSizeEx: INVALID_FILE_SIZE is both an error and a legitimate 4GB-1 size.
    LARGE_INTEGER size {};
    if (!GetFileSizeEx(shimFile.get(), &size)) [[unlikely]]
    {
        ReportShimFileError(L"Cannot read shim file", filename.data(), GetLastError());
        return {};
    }

    // ReadFile takes a DWORD count, so a shim past 4GB is an error, not a truncation.
    if (size.QuadPart < 0 || size.QuadPart > MAXDWORD) [[unlikely]]
    {
        ReportShimFileError(L"Cannot read shim file", filename.data(), ERROR_READ_FAULT);
        return {};
    }

    const DWORD fileSize = static_cast<DWORD>(size.QuadPart);
    std::vector<char> raw(fileSize);
    DWORD bytesRead = 0;
    bool readOk = true;
    DWORD readErr = ERROR_READ_FAULT;
    if (fileSize > 0)
    {
        readOk = ReadFile(shimFile.get(), raw.data(), fileSize, &bytesRead, nullptr) != FALSE;
        readErr = readOk ? ERROR_READ_FAULT : GetLastError();
        // Short read: the file shrank between the size query and ReadFile, so GetLastError() is 0.
        if (readOk && bytesRead != fileSize)
            readOk = false;
    }
    if (!readOk) [[unlikely]]
    {
        ReportShimFileError(L"Cannot read shim file", filename.data(), readErr);
        return {};
    }

    // Strict: a line that is not valid UTF-8 is dropped, not decoded into U+FFFD.
    constexpr std::string_view c_bomUtf8 = "\xEF\xBB\xBF"sv;
    size_t bytePos = (raw.size() >= c_bomUtf8.size() && std::string_view {raw.data(), c_bomUtf8.size()} == c_bomUtf8) ? c_bomUtf8.size() : 0;

    std::vector<std::wstring> decoded;
    decoded.reserve(8);
    while (bytePos < raw.size())
    {
        size_t lineEnd = bytePos;
        while (lineEnd < raw.size() && raw[lineEnd] != '\n')
            ++lineEnd;
        const char* lineData = raw.data() + bytePos;
        const int lineBytes = static_cast<int>(lineEnd - bytePos);
        bytePos = lineEnd + 1;

        if (lineBytes == 0)
            continue;

        const int wideLen = MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, lineData, lineBytes, nullptr, 0);
        if (wideLen == 0)
        {
            WriteErrorW(L"Shim: invalid UTF-8 line in shim file\n");
            continue;
        }
        std::wstring line(static_cast<size_t>(wideLen), L'\0');
        MultiByteToWideChar(CP_UTF8, MB_ERR_INVALID_CHARS, lineData, lineBytes, line.data(), wideLen);

        // Classified here, not in a pass: only this loop sees every line.
        std::pair<std::wstring_view, std::wstring_view> field;
        if (ClassifyShimLine(TrimTrailingWhitespace(line), field) == LineKind::Malformed)
        {
            std::wstring msg = L"Shim: malformed line '";
            msg += TrimTrailingWhitespace(line);
            msg += L"' in shim file '";
            msg += filename.data();
            msg += L"': expected 'key = value'.\n";
            WriteErrorW(msg.c_str());
            return {};
        }

        decoded.push_back(std::move(line));
    }

    const std::wstring_view curDir = GetDirectory({filename.data(), filenameSize});

    // %~dp0 means the *target* exe directory, not the shim's own. Pass 1 resolves
    // the last path to absolute so pass 2 can expand %~dp0 against the right base.
    // A path value may itself use %~dp0, which there refers to the shim's own directory.
    std::wstring targetDir {curDir};
    std::optional<std::wstring> resolvedTarget;
    for (const auto& rawLine : decoded)
    {
        std::pair<std::wstring_view, std::wstring_view> field;
        if (ClassifyShimLine(TrimTrailingWhitespace(rawLine), field) != LineKind::Field || !IEquals(field.first, c_pathPrefix))
            continue;

        std::wstring pathVal(field.second);
        NormalizeArgsInPlace(pathVal, curDir);
        std::wstring expanded = ExpandAndUnquote(pathVal);
        resolvedTarget = ResolveTarget(expanded);
        targetDir = ResolveAgainstBase(resolvedTarget.value_or(expanded), curDir);
    }

    ShimInfo info;
    info.resolved = resolvedTarget;
    for (const auto& rawLine : decoded)
    {
        std::pair<std::wstring_view, std::wstring_view> field;
        if (ClassifyShimLine(TrimTrailingWhitespace(rawLine), field) != LineKind::Field)
            continue;

        const auto& [name, value] = field;

        if (IEquals(name, c_pathPrefix))
        {
            std::wstring pathVal(value);
            NormalizeArgsInPlace(pathVal, curDir);
            info.path = ExpandAndUnquote(pathVal);
        }
        else if (IEquals(name, c_argsPrefix))
        {
            std::wstring argsStr(value);
            NormalizeArgsInPlace(argsStr, targetDir, curDir);

            if (!argsStr.empty())
            {
                int shimArgc = 0;
                LPWSTR* shimArgv = CommandLineToArgvW(argsStr.c_str(), &shimArgc);
                if (shimArgv && shimArgc > 0)
                {
                    for (int i = 0; i < shimArgc; ++i)
                    {
                        info.args.emplace_back(shimArgv[i]);
                    }
                    LocalFree(shimArgv);
                }
            }
        }
        else if (IEquals(name, c_cwdPrefix) || IEquals(name, c_workdirPrefix))
        {
            std::wstring cwdVal(value);
            NormalizeArgsInPlace(cwdVal, targetDir, curDir);
            info.cwd = ExpandAndUnquote(cwdVal);
        }
        else if (IEquals(name, c_elevatePrefix) || IEquals(name, c_runasPrefix))
        {
            info.elevate = ParseBool(value);
        }
        else
        {
            std::wstring_view forceName = name;
            StripPrefixIgnoreCase(forceName, L"env!:"sv);
            if (forceName.size() != name.size())
            {
                if (forceName.empty())
                {
                    WriteErrorW(L"Shim: empty variable name after 'env!:' in shim file\n");
                    continue;
                }

                std::wstring envVal(value);
                NormalizeArgsInPlace(envVal, targetDir, curDir);
                info.env.push_back({std::wstring(forceName), ExpandAndUnquote(envVal), false});
                continue;
            }

            std::wstring_view envName = name;
            StripPrefixIgnoreCase(envName, L"env?:"sv);
            if (envName.size() == name.size())
                StripPrefixIgnoreCase(envName, c_envPrefix);
            if (envName.empty())
            {
                WriteErrorW(L"Shim: empty variable name after 'env:' or 'env?:' in shim file\n");
                continue;
            }

            std::wstring envVal(value);
            NormalizeArgsInPlace(envVal, targetDir, curDir);
            info.env.push_back({std::wstring(envName), ExpandAndUnquote(envVal), true});
        }
    }

    if (!info.path || info.path->empty())
    {
        // Reset, not just report: MakeProcess has its own copy of this check.
        info.path.reset();
        std::wstring msg = L"Shim: 'path' not found in shim file '";
        msg += filename.data();
        msg += L"'.\n";
        WriteErrorW(msg.c_str());
    }
    else if (info.path->front() == L'\\' || info.path->front() == L'/')
    {
        info.path.reset();
        std::wstring msg = L"Shim: 'path' must not begin with a separator in shim file '";
        msg += filename.data();
        msg += L"'.\n";
        WriteErrorW(msg.c_str());
    }

    return info;
}

[[nodiscard]] ProcessResult LaunchElevated(const std::wstring& path, const std::wstring& params, const wchar_t* cwd, HANDLE jobHandle) noexcept
{
    ProcessResult result;

    SHELLEXECUTEINFOW sei {};
    sei.cbSize = sizeof(sei);
    sei.fMask = SEE_MASK_NOCLOSEPROCESS;
    sei.lpFile = path.c_str();
    sei.lpParameters = params.empty() ? nullptr : params.c_str();
    sei.lpDirectory = cwd;
    sei.lpVerb = L"runas";
    sei.nShow = SW_SHOW;

    if (!ShellExecuteExW(&sei))
    {
        // On failure hInstApp holds an SE_ERR_* value (<=32); otherwise use GetLastError.
        DWORD err = static_cast<DWORD>(reinterpret_cast<INT_PTR>(sei.hInstApp));
        if (err > 32)
            err = GetLastError();
        if (err == 0)
            err = ERROR_INVALID_FUNCTION;
        WriteErrorW(L"Shim: Unable to create elevated process");
        WriteErrorSys(err);
        return result;
    }

    result.process.reset(sei.hProcess);
    if (jobHandle && result.process && !AssignProcessToJobObject(jobHandle, result.process.get())) [[unlikely]]
    {
        WriteErrorW(L"Shim: Could not assign process to job object");
        WriteErrorSys(GetLastError());
    }

    return result;
}

// Member from creation, so a shim killed mid-launch cannot leave the child behind; false when
// the platform has no such attribute, which is the only case that creates it suspended instead.
[[nodiscard]] bool AttachJobList(HANDLE* jobHandle, STARTUPINFOEXW& siex, std::vector<std::byte>& storage)
{
    SIZE_T size = 0;
    InitializeProcThreadAttributeList(nullptr, 1, 0, &size);
    storage.resize(size);
    siex.lpAttributeList = reinterpret_cast<LPPROC_THREAD_ATTRIBUTE_LIST>(storage.data());
    if (!InitializeProcThreadAttributeList(siex.lpAttributeList, 1, 0, &size)) [[unlikely]]
        return false;
    if (!UpdateProcThreadAttribute(siex.lpAttributeList, 0, PROC_THREAD_ATTRIBUTE_JOB_LIST, jobHandle, sizeof(HANDLE), nullptr, nullptr)) [[unlikely]]
    {
        DeleteProcThreadAttributeList(siex.lpAttributeList);
        return false;
    }
    return true;
}

[[nodiscard]] ProcessResult MakeProcess(const ShimInfo& info, HANDLE jobHandle)
{
    ProcessResult result;

    if (!info.path || info.path->empty()) [[unlikely]]
        return result;

    // Child inherits the updated environment block, hence before CreateProcessW.
    auto setEnv = [](const std::wstring& name, const std::wstring& value) {
        if (!SetEnvironmentVariableW(name.c_str(), value.c_str())) [[unlikely]]
        {
            std::wstring msg = L"Shim: Could not set environment variable '";
            msg += name;
            msg += L"'";
            WriteErrorW(msg.c_str());
            WriteErrorSys(GetLastError());
        }
    };

    for (const auto& env : info.env)
    {
        if (env.isDefault)
        {
            wchar_t existing;
            if (GetEnvironmentVariableW(env.name.c_str(), &existing, 1) != 0)
                continue;
        }
        setEnv(env.name, env.value);
    }

    const std::wstring& path = info.resolved ? *info.resolved : *info.path;
    const auto* cwd = info.cwd ? info.cwd->c_str() : nullptr;
    std::wstring cmd = BuildCommandLine(path, info.args);

    // A bare name that was not found is a launch failure, not a wider search.
    if (!info.resolved)
    {
        std::wstring msg = L"Shim: Could not create process with command '";
        msg += cmd;
        msg += L"'";
        WriteErrorW(msg.c_str());
        WriteErrorSys(ERROR_FILE_NOT_FOUND);
        return result;
    }

    if (info.elevate) [[unlikely]]
        return LaunchElevated(path, BuildParams(info.args), cwd, jobHandle);

    STARTUPINFOEXW siex {};
    siex.StartupInfo.cb = sizeof(siex.StartupInfo);
    GetStartupInfoW(&siex.StartupInfo);
    EnsureStandardHandles(siex.StartupInfo);

    PROCESS_INFORMATION pi {};

    DWORD consolePid = 0;
    DWORD creationFlags = 0;

    // GetConsoleProcessList, not GetConsoleWindow: NULL also means a windowless console.
    // Without the flag a console target gets a fresh windowed console; the flag is right
    // only when the creator owns the output -- otherwise it needs a console of its own.
    if (GetConsoleProcessList(&consolePid, 1) == 0)
    {
        const HANDLE out = GetStdHandle(STD_OUTPUT_HANDLE);
        const bool creatorOwnsOutput = (siex.StartupInfo.dwFlags & STARTF_USESTDHANDLES) != 0 || (out != nullptr && out != INVALID_HANDLE_VALUE);
        if (creatorOwnsOutput)
            creationFlags |= CREATE_NO_WINDOW;
    }

    // SUSPENDED without the attribute only: then the child must join the job before it can spawn.
    std::vector<std::byte> attributeStorage;
    const bool inJob = jobHandle && AttachJobList(&jobHandle, siex, attributeStorage);
    if (inJob)
    {
        siex.StartupInfo.cb = sizeof(siex);
        creationFlags |= EXTENDED_STARTUPINFO_PRESENT;
    }
    else
    {
        creationFlags |= CREATE_SUSPENDED;
    }

    const BOOL created = CreateProcessW(nullptr, cmd.data(), nullptr, nullptr, TRUE, creationFlags, nullptr, cwd, &siex.StartupInfo, &pi);
    const DWORD createErr = created ? ERROR_SUCCESS : GetLastError();
    if (inJob)
        DeleteProcThreadAttributeList(siex.lpAttributeList);

    if (created)
    {
        result.thread.reset(pi.hThread);
        result.process.reset(pi.hProcess);

        if (inJob)
            return result;

        if (jobHandle && !AssignProcessToJobObject(jobHandle, pi.hProcess)) [[unlikely]]
        {
            WriteErrorW(L"Shim: Could not assign process to job object");
            WriteErrorSys(GetLastError());
        }

        // A failed resume leaves the child suspended while the shim waits on it forever.
        if (ResumeThread(result.thread.get()) == static_cast<DWORD>(-1)) [[unlikely]]
        {
            const DWORD resumeErr = GetLastError();
            WriteErrorW(L"Shim: Could not resume suspended process");
            WriteErrorSys(resumeErr);
            // No job to end when CreateJobObjectW failed, so terminate the child itself.
            if (jobHandle)
                TerminateJobObject(jobHandle, 1);
            else
                TerminateProcess(result.process.get(), 1);
            result.thread.reset();
            result.process.reset();
        }
    }
    else
    {
        // Target manifest requires elevation: retry through ShellExecuteExW.
        if (createErr == ERROR_ELEVATION_REQUIRED)
            return LaunchElevated(path, BuildParams(info.args), cwd, jobHandle);

        std::wstring msg = L"Shim: Could not create process with command '";
        msg += cmd;
        msg += L"'";
        WriteErrorW(msg.c_str());
        WriteErrorSys(createErr);
        return result;
    }

    return result;
}

} // anonymous namespace

int wmain(int argc, wchar_t* argv[])
{
    if (TryPrintVersion(argc, argv))
        return 0;

    auto info = GetShimInfo();

    if (!info.path) [[unlikely]]
    {
        return 1;
    }

    {
        int userArgc = 0;
        LPWSTR* userArgv = CommandLineToArgvW(GetCommandLineW(), &userArgc);
        if (userArgv && userArgc > 0)
        {
            for (int i = 1; i < userArgc; ++i)
            {
                info.args.emplace_back(userArgv[i]);
            }
            LocalFree(userArgv);
        }
    }

    // A GUI-subsystem shim would otherwise flash a console window. With args it
    // behaves as a CLI tool, so it re-attaches to the parent console for output.
    if (IsGuiSubsystem())
    {
        if (argc <= 1 && info.args.empty())
        {
            FreeConsole();
        }
        else
        {
            AttachConsole(ATTACH_PARENT_PROCESS);
        }
    }

    UniqueHandle jobHandle(CreateJobObjectW(nullptr, nullptr));
    if (jobHandle) [[likely]]
    {
        JOBOBJECT_EXTENDED_LIMIT_INFORMATION jeli {};
        jeli.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE | JOB_OBJECT_LIMIT_SILENT_BREAKAWAY_OK;
        if (!SetInformationJobObject(jobHandle.get(), JobObjectExtendedLimitInformation, &jeli, sizeof(jeli))) [[unlikely]]
        {
            WriteErrorW(L"Shim: Could not set job object limits");
            WriteErrorSys(GetLastError());
        }
    }
    else [[unlikely]]
    {
        WriteErrorW(L"Shim: Could not create job object");
        WriteErrorSys(GetLastError());
    }

    // Before spawn: a Ctrl event in the gap would kill the shim and
    // KILL_ON_JOB_CLOSE would take the child down with it.
    SetConsoleCtrlHandler(CtrlHandler, TRUE);

    auto [processHandle, threadHandle] = MakeProcess(info, jobHandle.get());

    if (!processHandle) [[unlikely]]
    {
        return 1;
    }

    if (WaitForSingleObject(processHandle.get(), INFINITE) == WAIT_FAILED) [[unlikely]]
    {
        WriteErrorW(L"Shim: Could not wait for process to exit");
        WriteErrorSys(GetLastError());
        return 1;
    }

    DWORD exitCode = 1;
    if (!GetExitCodeProcess(processHandle.get(), &exitCode)) [[unlikely]]
    {
        WriteErrorW(L"Shim: Could not get child exit code");
        WriteErrorSys(GetLastError());
        exitCode = 1;
    }

    return static_cast<int>(exitCode);
}
