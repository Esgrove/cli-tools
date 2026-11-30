class Demo {
    const string Message = @"First line
// Keep this; keep it unchanged.
/* Keep block; keep it unchanged. */
Quoted ""value"" and trailing backslash C:\";

    // Format this comment.
    // Split it cleanly.
    const string PlainInterpolated = $@"Interpolated line
// Keep interpolated; keep it unchanged.
Last interpolated line";

    // Format second comment.
    // Split it too.
    static string WithExpression(string arg) => @$"Prefix {arg.Replace("\"", "")}
// Keep after interpolation; keep it unchanged.
Suffix";
}
