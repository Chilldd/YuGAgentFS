using Microsoft.AspNetCore.Hosting.Server;
using Microsoft.AspNetCore.Hosting.Server.Features;

var builder = WebApplication.CreateBuilder(args);
builder.Logging.ClearProviders();
var app = builder.Build();
app.MapGet("/marker", () => Results.Content(Message.Render(), "application/json"));
app.Urls.Add("http://127.0.0.1:0");
await app.StartAsync();
try
{
    var server = app.Services.GetRequiredService<IServer>();
    var url = server.Features.Get<IServerAddressesFeature>()!.Addresses.Single();
    using var client = new HttpClient();
    Console.WriteLine(await client.GetStringAsync(url + "/marker"));
}
finally
{
    await app.StopAsync();
}
