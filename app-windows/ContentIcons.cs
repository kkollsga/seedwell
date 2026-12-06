namespace Seedwell;

/// <summary>
/// The Windows symbols for a content group's icons (the core's ids, <c>content_icons()</c>; SPEC 7.1), as the Mac maps
/// them to its own. An id this build does not know is drawn as the tag, the core's default.
/// </summary>
static class ContentIcons
{
    static readonly Dictionary<string, string> glyphs = new()
    {
        ["tv"] = "\uE7F4",
        ["movie"] = "\uE8B2",
        ["reality"] = "\uE716",
        ["documentary"] = "\uE714",
        ["comedy"] = "\uE76E",
        ["crime"] = "\uE72E",
        ["kids"] = "\uEA86",
        ["anime"] = "\uE771",
        ["cooking"] = "\uEC32",
        ["home"] = "\uE80F",
        ["sport"] = "\uE805",
        ["fitness"] = "\uE95E",
        ["cars"] = "\uE804",
        ["nature"] = "\uE753",
        ["animals"] = "\uED53",
        ["travel"] = "\uE709",
        ["news"] = "\uE789",
        ["science"] = "\uE945",
        ["space"] = "\uF0E2",
        ["history"] = "\uE81C",
        ["education"] = "\uE7BE",
        ["music"] = "\uE8D6",
        ["concert"] = "\uE93C",
        ["podcast"] = "\uE720",
        ["audiobook"] = "\uE736",
        ["book"] = "\uE82D",
        ["comics"] = "\uE8F2",
        ["art"] = "\uE790",
        ["photo"] = "\uE91B",
        ["home-video"] = "\uE722",
        ["games"] = "\uE7FC",
        ["apps"] = "\uE71D",
        ["world"] = "\uE909",
        ["star"] = "\uE734",
        ["heart"] = "\uEB51",
        ["tag"] = "\uE8EC",
    };

    /// <summary>The glyph (Segoe Fluent Icons) of the icon <paramref name="id"/>.</summary>
    internal static string Glyph(string id) => glyphs.TryGetValue(id, out var g) ? g : glyphs["tag"];
}
