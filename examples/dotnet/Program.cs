using System;
using System.Text;
using Quercus;
using System.IO;
using System.Text.Json;

// Import mode writes only to stdout. Never follow embedded paths.
if (args is ["import-aep", var file])
{
    if (new FileInfo(file).Length > 128 * 1024 * 1024)
        throw new InvalidDataException("AEP exceeds the import limit.");
    var report = Composition.ImportAep(File.ReadAllBytes(file));
    using var output = Console.OpenStandardOutput();
    output.Write(report);
    return;
}

using var scene = Composition.Load("""
{
  "version": 1,
  "root": {
    "size": [2,1], "duration": [2,1],
    "layers": [
      {"id":1, "source":{"solid":{"size":[2,1],"rgba":[0,0,255,255]}}},
      {"id":2, "source":{"media":{"name":"icon","size":[1,1]}},
       "curves":{"x":[{"time":[0,1],"value":0},{"time":[1,1],"value":1}]}}
    ]
  }
}
"""u8);
using var loaded = Composition.Load(scene.Save());
Console.WriteLine(Encoding.UTF8.GetString(loaded.Plan(1, 1)));
byte[] icon = [255, 0, 0, 255];
byte[] expected = [0, 0, 255, 255, 255, 0, 0, 255];
if (!loaded.Render(1, 1, icon).AsSpan().SequenceEqual(expected))
    throw new Exception("Unexpected composite pixels.");
Console.WriteLine("Composition round trip passed.");

// Optional end-to-end run with a local clip and a new MP4 destination.
if (args.Length >= 2)
{
    using var video = Composition.Load("""
    {"version":1,"root":{"size":[128,72],"duration":[1,2],"layers":[
      {"id":1,"audio":{},"source":{"media":{"name":"clip","size":[128,72]}}},
      {"id":2,"source":{"ellipse":{"size":[24,24],"rgba":[200,32,16,220]}},
       "curves":{"x":[{"time":[0,1],"value":0},{"time":[1,2],"value":100}]}},
      {"id":3,"source":{"text":{"size":[120,36],"text":"Oak","points":14,"rgba":[255,255,255,255]}}}
    ]}}
    """u8);
    var bindings = JsonSerializer.SerializeToUtf8Bytes(new { clip = args[0] });
    using var player = video.CreatePlayer(bindings, 8);
    Console.WriteLine($"Compositor {player.Backend}");
    player.Audio(0, new float[4096]);
    var small = new byte[player.PreviewBytes(4)];
    if (small.Length != 32 * 18 * 4) throw new Exception("Incorrect quarter-resolution size.");
    player.Render(0, 1, small, 4);
    var pixels = new byte[player.FrameBytes];
    player.Render(0, 1, pixels);
    var reference = (byte[])pixels.Clone();
    player.Render(2, 5, pixels);
    if (pixels.AsSpan().SequenceEqual(reference)) throw new Exception("Static preview");
    player.Render(0, 1, pixels);
    if (!pixels.AsSpan().SequenceEqual(reference)) throw new Exception("Inconsistent seek");
    player.ExportVideo(args[1], 10, 1);
    Console.WriteLine("Media playback and export passed.");
}

if (args.Length >= 3)
{
    var data = File.ReadAllBytes(args[2]);
    using var report = JsonDocument.Parse(Composition.ImportAep(data));
    foreach (var comp in report.RootElement.GetProperty("compositions").EnumerateArray())
    {
        using var imported = Composition.Load(Encoding.UTF8.GetBytes(comp.GetProperty("document").GetRawText()));
        Console.WriteLine($"Imported {comp.GetProperty("name").GetString()}");
    }
    Console.WriteLine(report.RootElement.GetProperty("warnings"));
}
