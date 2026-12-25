# SPDX-FileCopyrightText: 2025 igniter_css contributors <https://github.com/ash-project/igniter_css/graphs/contributors>
#
# SPDX-License-Identifier: MIT

defmodule IgniterCss.DeepTextTest do
  @moduledoc """
  Deeply nested or broken CSS is read, or refused with an error.

  Each text is read by every kind of call in a separate Erlang system, so one
  that is not read fails its own test and no other.
  """

  use ExUnit.Case, async: true

  @times 5_000

  # {a name, what comes first, what is repeated, what is repeated after it, the end}
  @texts [
    {"rules with a missing colon", "", ".a{color red;}\n", "", ""},
    {"blocks holding a number", "", "@layer a{1px}", "", ""},
    {"broken rules in blocks", "", "@layer a{.b{color red}}\n", "", ""},
    {"nested rules after an escaped quote", ~S(a\"{}), "a{", "}", ""},
    {"nested rules after an open quote", "a'\n", "a{", "}", ""},
    {"nested blocks", "", "@layer a{", "}", ""},
    {"nested selectors", "", ":is(", ")", "{}"},
    {"a long selector", "a", " a", "", "{}"},
    {"a long sum", "a{width:calc(1", " + 1", "", ")}"},
    {"a long product", "a{width:calc(1", "*1", "", ")}"},
    {"a long media condition", "@media (a)", " and (a)", "", "{}"},
    {"a long supports condition", "@supports (a:b)", " or (a:b)", "", "{}"},
    {"a long negation", "@supports ", "not ", "", "(a:b){}"},
    {"a long container condition", "@container (a)", " or (a:b)", "", "{}"},
    {"a nested value", ~S(a{--x:\"), "(", ")", "}"},
    {"a selector with brackets in it", "a:is(", "{a{b:c}::)}@include ", "", "){}"},
    {"brackets that do not match", "@property --a{syntax:", ~S"}/ <}U+{\(\)", "", "}"}
  ]

  for {name, first, open, close, last} <- @texts do
    test "#{name}" do
      css = text(unquote(first), unquote(open), unquote(close), unquote(last), @times)
      # Errors are placed one by one, so the checks get a shorter text.
      short = text(unquote(first), unquote(open), unquote(close), unquote(last), 600)

      in_own_system(fn call ->
        assert {status, _} = call.(IgniterCss, :list_at_rules, [css])
        assert status in [:ok, :error]
        assert {status, _} = call.(IgniterCss, :remove_at_rules, [css, []])
        assert status in [:ok, :error]
        assert {status, _} = call.(IgniterCss, :list_selectors, [css])
        assert status in [:ok, :error]
        assert {status, %IgniterCss.Validation{}} = call.(IgniterCss, :validate, [short])
        assert status in [:ok, :error]
        assert {status, %IgniterCss.Validation{}} = call.(IgniterCss, :validate_block, [short])
        assert status in [:ok, :error]
      end)
    end
  end

  test "a text read on the way is read as before" do
    css = String.duplicate(".a{color red;}\n", @times) <> ~s(@import "a.css";\n)

    in_own_system(fn call ->
      assert {:ok, at_rules} = call.(IgniterCss, :list_at_rules, [css])
      assert [%IgniterCss.AtRule{name: "import"}] = at_rules
    end)
  end

  defp text(first, open, close, last, times),
    do: first <> String.duplicate(open, times) <> String.duplicate(close, times) <> last

  defp in_own_system(fun) do
    {:ok, peer, _node} = :peer.start_link(%{connection: 0})
    :ok = :peer.call(peer, :code, :add_pathsa, [:code.get_path()])
    fun.(fn module, function, args -> :peer.call(peer, module, function, args, 60_000) end)
    :peer.stop(peer)
  end
end
