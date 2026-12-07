using System.Collections.Concurrent;

namespace IPhoneMirror.App.Localization
{
    internal static class LocalizationService
    {
        internal static string Get(string key) => key;
        internal static string Format(string key, params object?[] values) =>
            values.Length == 0 ? key : $"{key}: {string.Join(", ", values)}";
    }

    internal static class LocalizedText
    {
        internal static string Resource(string key, string value) => value;
        internal static string Format(string key, params object?[] values) =>
            values.Length == 0 ? key : $"{key}: {string.Join(", ", values)}";
        internal static bool IsLocalized(string value) => false;
        internal static string Join(string separator, IEnumerable<string?> values) =>
            string.Join(separator, values.Where(value => !string.IsNullOrWhiteSpace(value)));
        internal static string Refresh(string value) => value;
    }
}

namespace IPhoneMirror.App.Services
{
    internal static class DiagnosticLogger
    {
        private static readonly ConcurrentDictionary<string, byte> Once = new();
        internal static void ReverseControlWarning(string mode, string eventName, params (string Key, object? Value)[] fields) => Log("WARN", mode, eventName, fields);
        internal static void ReverseControl(string mode, string eventName, params (string Key, object? Value)[] fields) => Log("INFO", mode, eventName, fields);
        internal static void ReverseControlError(string mode, string eventName, params (string Key, object? Value)[] fields) => Log("ERROR", mode, eventName, fields);
        internal static void Exception(string mode, string eventName, Exception error, params (string Key, object? Value)[] fields) =>
            Log("ERROR", mode, eventName, fields.Append(("exception", error.ToString())).ToArray());
        internal static void ExceptionOnce(string onceKey, string mode, string eventName, Exception error, params (string Key, object? Value)[] fields)
        {
            if (Once.TryAdd(onceKey, 0)) Exception(mode, eventName, error, fields);
        }
        private static void Log(string level, string mode, string name, (string Key, object? Value)[] fields) =>
            Console.Error.WriteLine($"[{level}] {mode}/{name} {string.Join(" ", fields.Select(x => $"{x.Key}={x.Value}"))}");
    }

    internal sealed record DirectKeyboardRoute(string Target, string Transport, object Session, long Generation,
        Func<bool> IsCurrent, Func<byte, IReadOnlyCollection<byte>, Func<bool>?, Task> SendAsync,
        Func<ushort, ushort, string, Func<bool>?, Task>? SendButtonAsync = null,
        Func<string, Func<bool>?, Task>? PasteTextAsync = null,
        Func<Func<bool>?, Task>? ReadClipboardAsync = null)
    {
        internal bool SameSession(DirectKeyboardRoute other) =>
            ReferenceEquals(Session, other.Session) && Generation == other.Generation &&
            string.Equals(Target, other.Target, StringComparison.OrdinalIgnoreCase) && Transport == other.Transport;
    }
}